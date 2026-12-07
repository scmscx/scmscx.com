//! End-to-end tests for the map lifecycle: upload, view, the per-map metadata
//! endpoints, flags, tags, NSFW access control, and search.
//!
//! These need a real StarCraft map, because the upload endpoint parses the MPQ
//! and rejects anything that isn't one. We don't ship a fixture; instead each run
//! fetches one specific, hash-pinned map (see [`MAP_SHA256`]) from the origin via
//! `GET /api/maps/{hash}` and re-uploads it into the isolated per-test database.
//! Pinning the exact map (rather than picking a random featured one) keeps runs
//! deterministic. We hit the origin over its wireguard IP directly (like the
//! `bwmap` test util does) rather than `scmscx.com`, to bypass the reverse proxy's
//! rate limiting. The download is memoized for the whole test-binary run (see
//! [`sample_map`]), so the network is hit once, not per test.
//!
//! GSFS is off in the harness and Backblaze is a local directory
//! (`BACKBLAZE_LOCAL_DIR`), so an upload is staged under `./pending/`, the
//! Backblaze pumper ships it to that directory, and `GET /api/maps/{hash}` serves
//! it back from there: the same code path production uses, minus the network.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::{Client, StatusCode};
use tokio::sync::OnceCell;

use crate::harness::{client, cookie_value, json_body, Harness};

/// The origin server we borrow a real map from — reached over its wireguard IP
/// directly (as `bwmap`'s test util does) to skip the reverse proxy's rate limit.
const UPSTREAM: &str = "http://10.99.99.5:5000";

// ---------------------------------------------------------------------------
// Fixture: one specific, hash-pinned map, fetched from the origin at most once
// per machine and then served from an on-disk cache.
// ---------------------------------------------------------------------------

/// sha256 of the map we upload — also its mapblob hash, so `/api/maps/{this}`
/// serves exactly these bytes. It's the scmscx web-id `5sBzzTHk` ("LotR: The March
/// of Sauron II V4.3"), a *featured* map, so it won't be deleted out from under us.
/// The upload endpoint re-hashes the body and checks it against this, so a wrong or
/// corrupt download fails the upload loudly.
const MAP_SHA256: &str = "ef2390f7758f1ab573f74aed8124795b65169d0a4265ced7624428a1e088dbff";
/// Expected byte length of that map — a cheap sanity check on the download.
const MAP_LEN: usize = 2_123_577;

// Extra hash-pinned fixtures used where the default UMS map can't exercise a code
// path. All are featured/permanent maps fetched and hash-checked exactly like the
// default one; each `const` pairs the mapblob sha256 with its byte length.

/// A small melee (ladder) map — "| iCCup | Fighting Spirit 1.3" (web id `qsH9qbTG`).
/// Its forces carry the *opposite* property bits to the LotR UMS map — a Melee force
/// with random start locations and no allies/allied-victory/shared-vision, next to
/// an all-shared Observer force — which exercises the force-property bit decoding in
/// the states the single UMS map leaves constant.
const FIGHTING_SPIRIT_SHA256: &str =
    "15c7ca64d2e57088fe97c00c700e20eb0a65728ebce93e0373a85c8ec035f041";
const FIGHTING_SPIRIT_LEN: usize = 70_819;

/// An EUD map — "Income Wars (with EUDs)" (web id `Vch33HpH`). Its triggers reference
/// extended unit-death addresses outside the normal death table, so its
/// get/set-death-EUD counters are non-zero — unlike a normal map, where they're all
/// zero and the counting logic can't be observed.
const INCOME_WARS_SHA256: &str = "3b77b0f17e3e757a776882379bc9c7c2f55c5eac2e037f08a48040d5191ba8af";
const INCOME_WARS_LEN: usize = 487_789;

/// An extended-unit (EUP) map with placed units whose *owner* is out of the normal
/// 0..=11 range — "포커 디펜스 1.2v" (web id `7pfzG5bc`). `get_eups` (which selects
/// units with `owner > 12 || unit_id > 227`) returns 39 units here (all owner-side),
/// exercising the `owner > 12` comparison a normal map leaves empty.
const POKER_DEFENSE_SHA256: &str =
    "d7b56e2a9004ed2d8feebae185b77ee76889f9a86beeb0ed232869302e668aad";
const POKER_DEFENSE_LEN: usize = 99_420;

/// An EUP map with placed units whose *unit id* is out of the normal 0..=227 range —
/// "Untitled Scenario" (web id `cgD56Bkk`). `get_eups` returns 7 units here (all
/// unit-id-side, owners in range), exercising the `unit_id > 227` comparison.
const UNTITLED_EUP_SHA256: &str =
    "dad825509d47223bd11c21eaf993cc873f3a78dc4e2ae61c2294e78fb7d18701";
const UNTITLED_EUP_LEN: usize = 545_106;

/// An original (pre-Brood War, CHK version 59) map — "Defend the Temple  *FINAL*"
/// (web id `H8th359V`). It carries only the legacy UNIS unit settings section, no
/// UNIx, so it is the one fixture that reaches the UNIS branch of the units
/// endpoint: 58 units override their default settings, 26 of them with a name.
const DEFEND_THE_TEMPLE_SHA256: &str =
    "d2dd2df3662ced4dadb30518ff78f436c771b4fc12bc4b1eade2e9efb8a68b74";
const DEFEND_THE_TEMPLE_LEN: usize = 62_624;

/// On-disk cache location for a pinned map, shared across test *processes*. Keyed by
/// the map's sha256, so bumping a fixture hash automatically misses the old entry.
/// Lives under the system temp dir (swept on reboot).
fn map_cache_path(sha256: &str) -> PathBuf {
    env::temp_dir().join("scmscx-e2e-map-cache").join(sha256)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Fetch a hash-pinned map's bytes: served from the on-disk cache when a previous
/// process left an intact copy, otherwise fetched once from the origin and cached.
/// Shared by every fixture (keyed by sha256).
///
/// Why the disk cache: cargo-mutants reruns the whole suite in a fresh process per
/// mutant, so without it each fixture would be re-downloaded hundreds of times per
/// `make mutants` sweep, hammering the origin (which we reach over wireguard
/// specifically to bypass the reverse proxy's rate limiter, so nothing would
/// throttle it). One cached copy turns that back into a single download per map.
async fn download_and_cache(sha256: &str, len: usize) -> Vec<u8> {
    let cache = map_cache_path(sha256);

    // Fast path: a cached copy that still matches the pinned hash. A partial or
    // corrupt file fails the checks and falls through to a fresh fetch.
    if let Ok(bytes) = fs::read(&cache) {
        if bytes.len() == len && sha256_hex(&bytes) == sha256 {
            return bytes;
        }
    }

    let c = Client::builder()
        .timeout(Duration::from_mins(1))
        .build()
        .unwrap();

    // "norecord" in the UA suppresses the origin's download counter.
    let bytes = c
        .get(format!("{UPSTREAM}/api/maps/{sha256}"))
        .header("user-agent", "scmscx-e2e-norecord")
        .send()
        .await
        .expect("GET map blob from the origin")
        .error_for_status()
        .expect("map blob has a success status")
        .bytes()
        .await
        .expect("read map blob body")
        .to_vec();
    assert_eq!(
        bytes.len(),
        len,
        "pinned map {sha256} changed size unexpectedly"
    );
    assert_eq!(
        sha256_hex(&bytes),
        sha256,
        "origin served a map whose sha256 doesn't match {sha256}"
    );

    // Cache for the next process: write to a unique temp file then rename, so a
    // concurrent reader never observes a partial file and racing writers just both
    // land identical bytes.
    if let Some(dir) = cache.parent() {
        if fs::create_dir_all(dir).is_ok() {
            let tmp = dir.join(format!(".{}.{}.tmp", sha256, std::process::id()));
            if fs::write(&tmp, &bytes).is_ok() {
                let _ = fs::rename(&tmp, &cache);
            }
        }
    }

    bytes
}

/// The default fixture (LotR: The March of Sauron II) — a large UMS map used by most
/// tests via [`upload_map`]. Memoized so one test binary reads it at most once.
async fn sample_map() -> &'static [u8] {
    static CELL: OnceCell<Vec<u8>> = OnceCell::const_new();
    CELL.get_or_init(|| download_and_cache(MAP_SHA256, MAP_LEN))
        .await
}

// ---------------------------------------------------------------------------
// Auth + upload helpers.
// ---------------------------------------------------------------------------

/// A logged-in account, carried as a cookie header on subsequent requests.
struct Auth {
    username: String,
    token: String,
}

impl Auth {
    fn cookie(&self) -> String {
        format!("username={}; token={}", self.username, self.token)
    }
}

/// Register `username` and return its session cookies.
async fn register(c: &Client, h: &Harness, username: &str) -> Auth {
    let resp = c
        .post(h.url("/api/register"))
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "username": username,
                "password": "pw",
                "password_confirm": "pw",
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "register {username}");
    let token = cookie_value(&resp, "token").expect("register sets a token cookie");
    Auth {
        username: username.to_string(),
        token,
    }
}

/// Upload a map body into this harness under `filename`, declaring `sha256` (the
/// upload endpoint re-hashes the body and checks it). When `auth` is set the map is
/// owned by that account (required to later flag/tag it). Returns the new map's web
/// id — the same identifier search results and URLs use.
async fn upload_bytes(
    c: &Client,
    h: &Harness,
    auth: Option<&Auth>,
    filename: &str,
    sha256: &str,
    bytes: Vec<u8>,
) -> String {
    upload_bytes_at(c, h, auth, filename, sha256, bytes, 1_700_000_000_000).await
}

/// [`upload_bytes`] with the file's `last_modified` (ms) spelled out, for tests
/// that need two filenames of one map to carry different times.
async fn upload_bytes_at(
    c: &Client,
    h: &Harness,
    auth: Option<&Auth>,
    filename: &str,
    sha256: &str,
    bytes: Vec<u8>,
    last_modified: i64,
) -> String {
    // Metadata rides in the query string; the raw bytes are the request body.
    let url = h.url(&format!(
        "/api/uiv2/upload-map?filename={filename}&sha256={sha256}&last_modified={last_modified}&length={}&playlist=e2e",
        bytes.len(),
    ));
    let mut req = c.post(url).body(bytes);
    if let Some(a) = auth {
        req = req.header("cookie", a.cookie());
    }
    let resp = req.send().await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "upload-map should return 200"
    );
    let body = json_body(resp).await;
    // Success is a JSON string (the web id); a rejected/blacklisted map is `-1`.
    body.as_str()
        .unwrap_or_else(|| panic!("upload returned a non-string body (map rejected?): {body}"))
        .to_string()
}

/// Upload the default sample map ([`sample_map`]). Most tests use this.
async fn upload_map(c: &Client, h: &Harness, auth: Option<&Auth>, filename: &str) -> String {
    upload_bytes(
        c,
        h,
        auth,
        filename,
        MAP_SHA256,
        sample_map().await.to_vec(),
    )
    .await
}

/// Upload an arbitrary hash-pinned fixture (e.g. [`FIGHTING_SPIRIT_SHA256`]).
async fn upload_fixture(
    c: &Client,
    h: &Harness,
    auth: Option<&Auth>,
    filename: &str,
    sha256: &str,
    len: usize,
) -> String {
    let bytes = download_and_cache(sha256, len).await;
    upload_bytes(c, h, auth, filename, sha256, bytes).await
}

/// The web ids returned by `GET /api/uiv2/search/{query}`.
async fn search_ids(c: &Client, h: &Harness, query: &str) -> Vec<String> {
    let resp = c
        .get(h.url(&format!("/api/uiv2/search/{query}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "search {query}");
    json_body(resp).await["maps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str().map(str::to_string))
        .collect()
}

/// The `last_modified` a search reports for map `id`. `path` is the whole search
/// URL path (with query string), so callers can pick the empty-query or the
/// keyword branch.
async fn search_last_modified(c: &Client, h: &Harness, path: &str, id: &str) -> i64 {
    let resp = c.get(h.url(path)).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "search {path}");
    let body = json_body(resp).await;
    body["maps"]
        .as_array()
        .unwrap_or_else(|| panic!("search {path} returned no maps array: {body}"))
        .iter()
        .find(|m| m["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("search {path} did not return map {id}: {body}"))["last_modified"]
        .as_i64()
        .expect("last_modified is a number")
}

/// The numeric internal (DB) id of a map, read back from `map_info`. Needed to
/// fetch the map's `chkblob` hash via the harness DB helper for the chk-hash-keyed
/// endpoints.
async fn map_internal_id(c: &Client, h: &Harness, web_id: &str) -> i64 {
    let info = json_body(
        c.get(h.url(&format!("/api/uiv2/map_info/{web_id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    info["internal_id"]
        .as_i64()
        .expect("map_info carries a numeric internal_id")
}

/// Build a `[{key,value},...]` tags request body.
fn tags_body(pairs: &[(&str, &str)]) -> String {
    serde_json::Value::Array(
        pairs
            .iter()
            .map(|(k, v)| serde_json::json!({ "key": k, "value": v }))
            .collect(),
    )
    .to_string()
}

// ---------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------

/// The server-rendered `/map/{id}` page. Three things are pinned: (1) a numeric id
/// 301-redirects to its web-id URL while a non-numeric or too-long id does not
/// (guarding the `all_numeric && len < 8` routing predicate and its boundary);
/// (2) the parsed scenario name and description are rendered into the HTML (guarding
/// the string-number lookups); (3) a normal map's page is served (200) to an
/// anonymous visitor (guarding the blackhole gate against an `&&`→`||` flip that
/// would 404 every map).
#[tokio::test]
async fn map_page_ssr_renders_and_routes() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "ssrmapowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2essrmap.scx").await;

    // A short numeric id is a raw DB id → 301 to its web-id URL.
    assert_eq!(
        c.get(h.url("/map/123")).send().await.unwrap().status(),
        StatusCode::PERMANENT_REDIRECT,
        "a numeric map id redirects to its web id"
    );
    // Non-numeric (decoded as a web id, which fails) and 8+ all-digit (past the
    // `len < 8` guard, so treated as a web id, which fails) are both 404 — not
    // redirects.
    for bad in ["/map/abc", "/map/12345678"] {
        assert_eq!(
            c.get(h.url(bad)).send().await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{bad} is a 404, not a redirect"
        );
    }

    // The real map's page renders (200, anonymously) with its scenario name and
    // description baked into the HTML server-side.
    let resp = c.get(h.url(&format!("/map/{id}"))).send().await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "a normal map's page is visible to anonymous visitors"
    );
    let html = resp.text().await.unwrap();
    assert!(
        html.contains("March of Sauron"),
        "the scenario name is rendered into the page"
    );
    assert!(
        html.contains("War of the Ring"),
        "the scenario description is rendered into the page"
    );
}

/// The image endpoints' access control. The chk-hash full-res route
/// (`/api/chk/{hash}/map_img`) is deliberately ungated, so it takes no part in the
/// access-control assertions; we only pin that its GSFS-miss 404 is `no-cache` (a
/// transient miss must not be cached at the edge). The minimap endpoint has a local
/// fallback, so its blackhole gate is observable on the body: a blackholed map's
/// minimap is 404 to an anonymous viewer but still served to its owner.
#[tokio::test]
async fn image_endpoints_gate_access() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "imgowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2eimg.scx").await;
    let internal_id = map_internal_id(&c, &h, &id).await;
    let chkhash = h
        .db_text("select chkblob from map where id = $1", internal_id)
        .await;

    // The chk-hash full-res route is ungated; with GSFS off it 404s. Pin that this
    // transient miss is not cached at the edge — otherwise, once the image is pumped
    // to GSFS, the edge would keep serving the stale 404.
    let map_img_resp = c
        .get(h.url(&format!("/api/chk/{chkhash}/map_img")))
        .send()
        .await
        .unwrap();
    assert_eq!(
        map_img_resp.status(),
        StatusCode::NOT_FOUND,
        "map_img 404s when GSFS has no object"
    );
    assert_eq!(
        map_img_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-cache"),
        "a transient GSFS-miss 404 must not be cached"
    );

    // Blackhole it, then check the minimap's owner-vs-anonymous gate.
    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/blackholed")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        c.get(h.url(&format!("/api/uiv2/minimap/{id}")))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "a blackholed map's minimap is hidden from anonymous viewers"
    );
    assert_eq!(
        c.get(h.url(&format!("/api/uiv2/minimap/{id}")))
            .header("cookie", owner.cookie())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "blackholing is a moderation action, so it hides the minimap from the \
         uploader too — only the admin is exempt"
    );
}

/// `map_info` doesn't just echo DB columns — it parses the CHK and derives a whole
/// `properties`/`forces`/`wavs` structure. This pins that derivation against the
/// hash-fixed fixture map so a mutation to any of the parsing/bit-twiddling/counting
/// logic (force-property flag bits, the location-degeneracy filter, the wav-action
/// match arms, the scenario-description lookup) changes an asserted value and fails.
///
/// The fixture is a normal (non-EUD) UMS map, so its EUP / death-EUD / trigger-list
/// counters are all zero; the mutants over *those* branches (map_info.rs ~250–306)
/// can only be killed by a map that actually contains extended-unit-death triggers,
/// which this fixture doesn't — see the suite notes.
#[tokio::test]
async fn map_info_reports_parsed_chk_structure() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "structowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2estruct.scx").await;

    let info = json_body(
        c.get(h.url(&format!("/api/uiv2/map_info/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;

    // Scenario name + description both come from string-table lookups gated on a
    // non-zero string number; the description lookup in particular is otherwise
    // unpinned.
    assert_eq!(info["scenario"], "LotR: The March of Sauron II V4.3");
    assert_eq!(
        info["scenario_description"],
        "Activate the nations of Middle Earth to fight The War of the Ring!"
    );

    // Per-player owner/side arrays are echoed straight from OWNR/SIDE.
    assert_eq!(
        info["player_owners"],
        serde_json::json!([6, 6, 6, 6, 6, 6, 6, 6, 0, 0, 0, 0])
    );
    assert_eq!(
        info["player_side"],
        serde_json::json!([1, 1, 1, 1, 1, 1, 1, 1, 7, 7, 7, 7])
    );

    // Forces: names (string-table vs the "Force N" fallback for string number 0),
    // the four property flags decoded bit-by-bit from force_properties, and the
    // players grouped into each force by equality on the force id.
    let force = |name: &str, players: serde_json::Value| {
        serde_json::json!({
            "name": name,
            "player_ids": players,
            "prop_random_start_location": false,
            "prop_allies": true,
            "prop_allied_victory": true,
            "prop_shared_vision": true,
        })
    };
    assert_eq!(
        info["forces"],
        serde_json::json!([
            force(
                "Gondor-Rohan-Eriador-Rhovanion",
                serde_json::json!([0, 1, 2, 3])
            ),
            force(
                "Mordor-Isen-Misty Mnts-Dol Guldur",
                serde_json::json!([4, 5, 6, 7])
            ),
            force("Force 3", serde_json::json!([])),
            force("Force 4", serde_json::json!([])),
        ]),
        "forces decode names, per-force players, and the four property bits"
    );

    // Derived counts over the parsed sections. `locations` in particular is a
    // filtered count (degenerate zero-area locations are dropped), which pins the
    // whole `!(left==right || top==bottom)` predicate.
    let props = &info["properties"];
    assert_eq!(props["ver"], 206);
    assert_eq!(props["width"], 256);
    assert_eq!(props["height"], 256);
    assert_eq!(props["tileset"], 0);
    assert_eq!(props["doodads"], 742);
    assert_eq!(props["sprites"], 416);
    assert_eq!(props["triggers"], 817);
    assert_eq!(props["briefing_triggers"], 8);
    assert_eq!(props["units"], 930);
    assert_eq!(props["unique_terrain_tiles"], 2147);
    assert_eq!(
        props["locations"], 219,
        "degenerate locations are filtered out"
    );

    // A normal map references only the in-range death table, so every EUD/EUP
    // counter is zero. Pinning them still kills any mutation that would make a
    // boundary unit/offset tip a counter positive on this map.
    assert_eq!(props["eups"], 0);
    assert_eq!(props["get_death_euds"], 0);
    assert_eq!(props["set_death_euds"], 0);
    assert_eq!(props["trigger_list_reads"], 0);
    assert_eq!(props["trigger_list_writes"], 0);

    // `wavs` is the de-duplicated set of every wave referenced by a PlayWav or
    // Transmission action (trigger or mission-briefing). Pinning the exact set kills
    // deletion of any wav-contributing match arm. HashSet order isn't stable, so
    // compare sorted.
    let mut wavs: Vec<String> = info["wavs"]
        .as_array()
        .expect("wavs is an array")
        .iter()
        .map(|w| w.as_str().unwrap().to_string())
        .collect();
    wavs.sort();
    let mut expected = vec![
        r"staredit\wav\A_Chantar.ogg",
        r"staredit\wav\City-Capture.ogg",
        r"staredit\wav\Dawrf.ogg",
        r"staredit\wav\Eriador.ogg",
        r"staredit\wav\Gondor.ogg",
        r"staredit\wav\Isen.ogg",
        r"staredit\wav\Khun March.ogg",
        r"staredit\wav\Mordor.ogg",
        r"staredit\wav\Moria.ogg",
        r"staredit\wav\Rohan.ogg",
        r"staredit\wav\VOXScrm_Wilhelm scream (ID 0477)_BSB.wav",
        r"staredit\wav\overrun.ogg",
        r"staredit\wav\sauron_welcome.wav",
    ];
    expected.sort_unstable();
    assert_eq!(wavs, expected, "the exact set of referenced wavs");
}

/// The four force-property flags are decoded bit-by-bit from `force_properties`. The
/// default UMS fixture leaves every force with the same bits set (random-start off,
/// the other three on), so a mutation to a bit that's constant across its forces is
/// invisible. This melee map carries the opposite polarity — a Melee force with
/// random-start ON and allies/allied-victory/shared-vision OFF, beside an all-on
/// Observer force — so each flag is asserted in both states and every bit's decode
/// (`&` mask, shift, and `> 0` test) is pinned.
#[tokio::test]
async fn map_info_force_properties_from_melee_map() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "meleeowner").await;
    let id = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "e2emelee.scx",
        FIGHTING_SPIRIT_SHA256,
        FIGHTING_SPIRIT_LEN,
    )
    .await;

    let info = json_body(
        c.get(h.url(&format!("/api/uiv2/map_info/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;

    let force = |name: &str, players: serde_json::Value, rand, ally, avic, vis| {
        serde_json::json!({
            "name": name,
            "player_ids": players,
            "prop_random_start_location": rand,
            "prop_allies": ally,
            "prop_allied_victory": avic,
            "prop_shared_vision": vis,
        })
    };
    assert_eq!(
        info["forces"],
        serde_json::json!([
            // Melee force: random-start ON, everything else OFF.
            force(
                "Players",
                serde_json::json!([0, 1, 2, 3]),
                true,
                false,
                false,
                false
            ),
            // Observer force: random-start OFF, everything else ON.
            force(
                "Observers",
                serde_json::json!([4, 5, 6, 7]),
                false,
                true,
                true,
                true
            ),
            force("Force 3", serde_json::json!([]), true, true, true, true),
            force("Force 4", serde_json::json!([]), true, true, true, true),
        ]),
        "force-property bits decode correctly in both polarities"
    );
}

/// `map_info` counts extended-unit-death (EUD) trigger references — reads and writes
/// of unit-death addresses that fall *outside* the normal death table. A normal map
/// has none (all these counters are zero), so the range checks and increments can't
/// be observed there. This EUD map does, so its `get_death_euds`/`set_death_euds`
/// counters are non-zero and pin that logic.
#[tokio::test]
async fn map_info_counts_extended_unit_deaths() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "eudowner").await;
    let id = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "e2eeud.scx",
        INCOME_WARS_SHA256,
        INCOME_WARS_LEN,
    )
    .await;

    let props = json_body(
        c.get(h.url(&format!("/api/uiv2/map_info/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await["properties"]
        .clone();
    assert_eq!(
        props["get_death_euds"], 60,
        "EUD death-read references are counted"
    );
    assert_eq!(
        props["set_death_euds"], 2020,
        "EUD death-write references are counted"
    );

    // The separate `trigger_list_reads`/`trigger_list_writes` counters tally EUD
    // references landing in the trigger-list region [0x51A280, 0x51A2E0). This map's
    // 60 death-reads and 2020 death-writes all sit elsewhere, so both are 0 — and
    // pinning that here (on a map that HAS heavy EUD traffic) kills the mutants that
    // widen the range check to sweep those references in: an `&&`→`||` makes it match
    // everything, and shifting a bound (`>=`→`<`, `<`→`>`) pulls this map's offsets
    // into range. The remaining boundary flips (`==`/`<=`) and the `+=` increments
    // need an offset that actually lands in the 96-byte window, which no available
    // fixture has — those are excluded in .cargo/mutants.toml.
    assert_eq!(
        props["trigger_list_reads"], 0,
        "none of this map's death-reads reference the trigger-list region"
    );
    assert_eq!(
        props["trigger_list_writes"], 0,
        "none of this map's death-writes reference the trigger-list region"
    );
}

/// `map_info`'s `eups` property counts placed units that are "extended" — unit id
/// out of 0..=227 (`unit_id > 227`) OR owner out of 0..=27 (`owner > 27`). A normal
/// map has none (pinned to 0 in `map_info_reports_parsed_chk_structure`), so the two
/// comparisons, their `||`, and the `+=` go untested there. These EUP fixtures each
/// populate exactly one side of the `||`: the counts (39 owner-side, 7 unit-id-side)
/// pin the whole expression — `||`→`&&` collapses either fixture's count to 0, a
/// `>`→`==` drops that fixture's whole set, and `+=`→`-=`/`*=` breaks the tally. (The
/// `>`→`>=` boundary — a placed unit of type exactly 227 or owner exactly 27 — is not
/// reachable with any available fixture and is excluded in .cargo/mutants.toml.)
///
/// Note this counter differs from `GET /api/chk/eups` (chk.rs `get_eups`), which uses
/// `owner > 12`; here the owner threshold is 27, so the two are pinned separately.
#[tokio::test]
async fn map_info_counts_extended_unit_placements() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "eupplacementowner").await;

    // Owner-extended (owner > 27, unit_id <= 227): 39 placements.
    let poker = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "poker_placements.scx",
        POKER_DEFENSE_SHA256,
        POKER_DEFENSE_LEN,
    )
    .await;
    let poker_props = json_body(
        c.get(h.url(&format!("/api/uiv2/map_info/{poker}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        poker_props["properties"]["eups"], 39,
        "the owner-extended EUP map has 39 extended placements"
    );

    // Unit-id-extended (unit_id > 227, owner in range): 7 placements.
    let untitled = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "untitled_placements.scx",
        UNTITLED_EUP_SHA256,
        UNTITLED_EUP_LEN,
    )
    .await;
    let untitled_props = json_body(
        c.get(h.url(&format!("/api/uiv2/map_info/{untitled}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        untitled_props["properties"]["eups"], 7,
        "the unit-id-extended EUP map has 7 extended placements"
    );
}

/// Upload a map as a logged-in user, then read it back through the view/metadata
/// endpoints: details name us as the uploader, and the filename we chose shows up.
#[tokio::test]
async fn map_upload_and_view() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "mapowner").await;
    let filename = "e2eviewmap.scx";
    let id = upload_map(&c, &h, Some(&owner), filename).await;

    // map_info: 200, a scenario name, and we are recorded as the uploader.
    let resp = c
        .get(h.url(&format!("/api/uiv2/map_info/{id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let info = json_body(resp).await;
    assert!(
        info["scenario"].is_string(),
        "scenario name present: {info}"
    );
    assert!(info["internal_id"].is_number());
    assert_eq!(
        info["meta"]["uploaded_by"].as_str(),
        Some("mapowner"),
        "the logged-in uploader owns the map"
    );

    // filenames / filenames2 include the name we uploaded under.
    let names = json_body(
        c.get(h.url(&format!("/api/uiv2/filenames/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        names
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(filename)),
        "filenames should include {filename}: {names}"
    );

    let names2 = json_body(
        c.get(h.url(&format!("/api/uiv2/filenames2/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        names2
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["filename"].as_str() == Some(filename)),
        "filenames2 should include {filename}: {names2}"
    );

    // timestamps and units are JSON arrays; replays is empty on a fresh map.
    for path in ["timestamps", "units"] {
        let resp = c
            .get(h.url(&format!("/api/uiv2/{path}/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
        assert!(
            json_body(resp).await.is_array(),
            "{path} should be an array"
        );
    }
    let replays = json_body(
        c.get(h.url(&format!("/api/uiv2/replays/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(replays, serde_json::json!([]), "a fresh map has no replays");
}

/// After a successful upload the raw map is staged under `./pending/` for the
/// pumpers. GSFS is off, so its copy stays put, named by hash; the Backblaze
/// pumper ships its copy to the (local) store. Assert both end up where they
/// should with the exact bytes we uploaded.
#[tokio::test]
async fn upload_stages_blob_by_hash_for_delivery() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "stageowner").await;
    upload_map(&c, &h, Some(&owner), "e2estage.scx").await;

    let bytes = sample_map().await;
    let pending = h.pending_dir();

    // gsfs: a file named exactly by the sha256, byte-identical to the map.
    let gsfs_blob = pending.join("gsfs").join(MAP_SHA256);
    let staged = std::fs::read(&gsfs_blob)
        .unwrap_or_else(|e| panic!("gsfs blob {gsfs_blob:?} should exist: {e}"));
    assert_eq!(
        staged.as_slice(),
        bytes,
        "gsfs blob must be the uploaded map's bytes"
    );

    // backblaze: the pumper ships the staged blob to the store and deletes it
    // from pending/.
    let stored = wait_for_backblaze_mapblob(&h).await;
    assert_eq!(
        stored.as_slice(),
        bytes,
        "the mapblob in backblaze must be the uploaded map's bytes"
    );
    assert_eq!(
        std::fs::read_dir(pending.join("backblaze"))
            .unwrap()
            .count(),
        0,
        "pending/backblaze should be drained once the blob is stored"
    );

    // The scratch copy used during staging is cleaned up.
    assert_eq!(
        std::fs::read_dir(pending.join("tmp")).unwrap().count(),
        0,
        "pending/tmp should be empty after a successful upload"
    );
}

/// Wait for the Backblaze pumper to put the sample map in the local store, and
/// return what it stored.
async fn wait_for_backblaze_mapblob(h: &Harness) -> Vec<u8> {
    let path = h
        .backblaze_dir()
        .join("seventyseven-mapblob")
        .join(MAP_SHA256);
    for _ in 0..150 {
        if let Ok(stored) = std::fs::read(&path) {
            return stored;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mapblob never reached the backblaze store at {path:?}");
}

/// The full download round trip: upload a map, let the pumper store it in
/// Backblaze, and download it back by hash, byte for byte. With GSFS off this
/// is the Backblaze fallback in `/api/maps/{hash}`.
#[tokio::test]
async fn uploaded_map_downloads_back_from_backblaze() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "dlowner").await;
    upload_map(&c, &h, Some(&owner), "e2edownload.scx").await;
    wait_for_backblaze_mapblob(&h).await;

    let resp = c
        .get(h.url(&format!("/api/maps/{MAP_SHA256}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()["cache-control"],
        "no-store",
        "downloads bump a counter, so must never be cached"
    );
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), sample_map().await, "downloaded bytes differ");
}

/// A mapblob Backblaze does not have is a 404, not a 500.
#[tokio::test]
async fn download_of_an_unknown_mapblob_is_not_found() {
    let h = Harness::start().await;
    let c = client();
    let missing = "0".repeat(64);
    let resp = c
        .get(h.url(&format!("/api/maps/{missing}")))
        // Skip the download counter, which insists the map exists.
        .header("user-agent", "norecord")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// The units endpoint lists exactly the units whose "use default settings" flag is
/// cleared in UNIx (`config == 0`), ordered by unit id, each with the stats the map
/// overrides it to and its custom name when it has one (`string_number != 0`).
/// Pinning both counts guards the two filters independently: 130 units are
/// overridden, and 124 of those are also renamed.
#[tokio::test]
async fn units_endpoint_lists_overridden_units() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "unitsowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2eunits.scx").await;

    let units = json_body(
        c.get(h.url(&format!("/api/uiv2/units/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let arr = units.as_array().expect("units is an array");
    assert_eq!(
        arr.len(),
        130,
        "the fixture map overrides exactly 130 units"
    );
    let ids: Vec<i64> = arr.iter().map(|u| u["unit_id"].as_i64().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "unit ids ascend");

    // A unit keeping its default name serves `null`, never an empty string.
    let named = arr.iter().filter(|u| !u["name"].is_null()).count();
    assert_eq!(named, 124, "124 of the overridden units are also renamed");
    assert!(
        arr.iter()
            .filter(|u| !u["name"].is_null())
            .all(|u| u["name"].as_str().is_some_and(|n| !n.is_empty())),
        "every name that is present is a non-empty string"
    );

    // Unit 0's stats verbatim; unit 4 stores a single 1/256th of a hit point,
    // which pins the fixed-point conversion.
    let unit0 = &arr[0];
    assert_eq!(unit0["unit_id"], 0);
    assert!(unit0["name"].is_string(), "unit 0 is renamed");
    assert_eq!(unit0["hit_points"], 580.0);
    assert_eq!(unit0["shield_points"], 0);
    assert_eq!(unit0["armor_points"], 0);
    assert_eq!(unit0["build_time"], 360);
    assert_eq!(unit0["mineral_cost"], 50);
    assert_eq!(unit0["gas_cost"], 0);
    assert_eq!(arr[4]["unit_id"], 4);
    assert_eq!(arr[4]["hit_points"], 1.0 / 256.0);
    assert_eq!(arr[4]["shield_points"], 100);
}

/// The same contract as [`units_endpoint_lists_overridden_units`], through the
/// legacy UNIS section: every other fixture carries UNIx, which the endpoint reads
/// first, so without this map the UNIS branch would go unexercised. That includes
/// the spoiler flag, which the UNIS branch once ignored, serving real names for
/// spoiler-flagged maps.
#[tokio::test]
async fn units_endpoint_reads_legacy_unis_section() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "unisowner").await;
    let id = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "e2eunis.scm",
        DEFEND_THE_TEMPLE_SHA256,
        DEFEND_THE_TEMPLE_LEN,
    )
    .await;

    let get_units = || async {
        json_body(
            c.get(h.url(&format!("/api/uiv2/units/{id}")))
                .send()
                .await
                .unwrap(),
        )
        .await
    };

    let units = get_units().await;
    let arr = units.as_array().expect("units is an array");
    assert_eq!(arr.len(), 58, "the fixture map overrides exactly 58 units");
    let named = arr.iter().filter(|u| !u["name"].is_null()).count();
    assert_eq!(named, 26, "26 of the overridden units are also renamed");

    // Unit 0 overrides its stats but keeps its default name.
    assert_eq!(
        arr[0],
        serde_json::json!({
            "unit_id": 0,
            "name": null,
            "hit_points": 100.0,
            "shield_points": 0,
            "armor_points": 0,
            "build_time": 360,
            "mineral_cost": 50,
            "gas_cost": 0,
        })
    );
    // Unit 10 overrides both. Its real name is pinned, not just checked for
    // presence: "SPOILER" is a non-empty string too, so only the exact name tells
    // an unflagged map apart from one whose names are being masked.
    let unit10 = arr
        .iter()
        .find(|u| u["unit_id"] == 10)
        .expect("unit 10 is overridden");
    assert_eq!(unit10["name"], "Insane One", "unit 10's custom name");
    assert_eq!(unit10["hit_points"], 160.0);
    assert_eq!(unit10["armor_points"], 160);

    // With the spoiler flag set, every custom name is masked; units that keep
    // their default name stay `null` rather than becoming "SPOILER".
    let resp = c
        .post(h.url(&format!("/api/flags/{id}/spoiler_unit_names")))
        .header("content-type", "application/json")
        .header("cookie", owner.cookie())
        .body("true")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "owner sets spoiler_unit_names"
    );

    let spoiled = get_units().await;
    let spoiled = spoiled.as_array().expect("units is an array");
    assert_eq!(spoiled.len(), 58);
    for (before, after) in arr.iter().zip(spoiled) {
        if before["name"].is_null() {
            assert!(after["name"].is_null(), "unnamed stays null: {after}");
        } else {
            assert_eq!(after["name"], "SPOILER", "named is masked: {after}");
        }
    }
}

/// The paginated map sitemap `/a.txt` lists the web ids of visible maps (first 50k,
/// offset 0). On a fresh DB it's empty; after an upload it must contain that map's
/// URL. The empty-DB case alone can't tell the real handler from one that always
/// returns nothing, so this uploads a map and asserts it appears.
#[tokio::test]
async fn sitemap_a_txt_lists_uploaded_map() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "sitemapowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2esitemap.scx").await;

    let body = c
        .get(h.url("/a.txt"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        body,
        format!("https://scmscx.com/map/{id}\n"),
        "a.txt lists the uploaded map's URL"
    );
}

/// Flags: readable by anyone, but writing needs login *and* ownership. Unknown
/// flag names are 404. A set value round-trips through get.
#[tokio::test]
async fn map_flags_require_ownership() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "flagowner").await;
    let intruder = register(&c, &h, "flagintruder").await;
    let id = upload_map(&c, &h, Some(&owner), "e2eflags.scx").await;

    let flag_url = |flag: &str| h.url(&format!("/api/flags/{id}/{flag}"));
    let set = |flag: &str, val: &str, cookie: Option<&str>| {
        let mut req = c
            .post(flag_url(flag))
            .header("content-type", "application/json")
            .body(val.to_string());
        if let Some(ck) = cookie {
            req = req.header("cookie", ck.to_string());
        }
        req.send()
    };

    // Default value is false, readable without auth.
    let resp = c.get(flag_url("nsfw")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        json_body(resp).await,
        serde_json::json!(false),
        "nsfw defaults to false"
    );

    // Every whitelisted flag column is readable (defaulting to false). This pins the
    // whole validate_flag whitelist: dropping any name makes it an unknown flag (404)
    // instead of a valid boolean.
    for flag in [
        "unfinished",
        "outdated",
        "broken",
        "spoiler_unit_names",
        "blackholed",
    ] {
        let resp = c.get(flag_url(flag)).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "flag {flag} is readable");
        assert_eq!(
            json_body(resp).await,
            serde_json::json!(false),
            "{flag} defaults to false"
        );
    }

    // Writing requires a session...
    assert_eq!(
        set("nsfw", "true", None).await.unwrap().status(),
        StatusCode::UNAUTHORIZED,
        "set flag without login is 401"
    );
    // ...and ownership: a different account is forbidden.
    assert_eq!(
        set("nsfw", "true", Some(&intruder.cookie()))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "a non-owner cannot set flags"
    );

    // The owner can set a flag, read it back, and clear it.
    assert_eq!(
        set("unfinished", "true", Some(&owner.cookie()))
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "owner sets the flag"
    );
    assert_eq!(
        json_body(c.get(flag_url("unfinished")).send().await.unwrap()).await,
        serde_json::json!(true)
    );
    assert_eq!(
        set("unfinished", "false", Some(&owner.cookie()))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        json_body(c.get(flag_url("unfinished")).send().await.unwrap()).await,
        serde_json::json!(false)
    );

    // An unknown flag name is 404 on both read and write.
    assert_eq!(
        c.get(flag_url("bogusflag")).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        set("bogusflag", "true", Some(&owner.cookie()))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "unknown flag is 404 even for the owner"
    );
}

/// Tags: public read, owner-only write. `set` replaces the whole set; `addtags`
/// appends. Non-owners are forbidden.
#[tokio::test]
async fn map_tags_set_add_and_ownership() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "tagowner").await;
    let intruder = register(&c, &h, "tagintruder").await;
    let id = upload_map(&c, &h, Some(&owner), "e2etags.scx").await;

    let tags_url = h.url(&format!("/api/tags/{id}"));
    let addtags_url = h.url(&format!("/api/addtags/{id}"));

    // Read is public and returns an array (upload seeds an autogen tag).
    let resp = c.get(&tags_url).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(json_body(resp).await.is_array());

    // Writing needs auth + ownership.
    assert_eq!(
        c.post(&tags_url)
            .header("content-type", "application/json")
            .body(tags_body(&[("a", "1")]))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        c.post(&tags_url)
            .header("cookie", intruder.cookie())
            .header("content-type", "application/json")
            .body(tags_body(&[("a", "1")]))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // The owner replaces all tags with exactly these two.
    assert_eq!(
        c.post(&tags_url)
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body(tags_body(&[("genre", "aeon"), ("difficulty", "hard")]))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let got = json_body(c.get(&tags_url).send().await.unwrap()).await;
    let mut kv: Vec<(String, String)> = got
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["key"].as_str().unwrap().to_string(),
                t["value"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    kv.sort();
    assert_eq!(
        kv,
        vec![
            ("difficulty".to_string(), "hard".to_string()),
            ("genre".to_string(), "aeon".to_string()),
        ],
        "set replaces all tags (autogen tag included)"
    );

    // addtags appends without dropping the existing ones.
    assert_eq!(
        c.post(&addtags_url)
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body(tags_body(&[("players", "8")]))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let got = json_body(c.get(&tags_url).send().await.unwrap()).await;
    let keys: BTreeSet<String> = got
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap().to_string())
        .collect();
    assert!(
        keys.contains("players") && keys.contains("genre") && keys.contains("difficulty"),
        "addtags appends to the existing tags: {got}"
    );
}

/// Flagging a map NSFW hides its details from anonymous users (403) while any
/// logged-in user can still see it.
#[tokio::test]
async fn nsfw_map_is_hidden_from_anonymous_users() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "nsfwowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2ensfw.scx").await;

    let info_url = h.url(&format!("/api/uiv2/map_info/{id}"));
    let minimap_url = h.url(&format!("/api/uiv2/minimap/{id}"));

    // Before flagging, an anonymous client can view the details.
    assert_eq!(
        c.get(&info_url).send().await.unwrap().status(),
        StatusCode::OK,
        "an sfw map is visible to anonymous users"
    );

    // The owner flags it NSFW.
    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/nsfw")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Anonymous is now forbidden from details and the minimap...
    assert_eq!(
        c.get(&info_url).send().await.unwrap().status(),
        StatusCode::FORBIDDEN,
        "anonymous is blocked from an NSFW map's details"
    );
    assert_eq!(
        c.get(&minimap_url).send().await.unwrap().status(),
        StatusCode::FORBIDDEN,
        "anonymous is blocked from an NSFW map's minimap"
    );

    // ...but any logged-in user can still view it.
    assert_eq!(
        c.get(&info_url)
            .header("cookie", owner.cookie())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "a logged-in user can view the NSFW map"
    );
}

/// Search returns the uploaded map for a query matching its (indexed) filename,
/// and does not return it for a disjoint query. The map is searchable immediately
/// because denormalization runs inside the upload transaction.
#[tokio::test]
async fn search_returns_uploaded_map_for_matching_query_only() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "searchowner").await;
    // The filename is indexed for search; embed a distinctive token in it.
    let id = upload_map(&c, &h, Some(&owner), "haystackmarker.scx").await;

    // A matching query returns our map...
    assert!(
        search_ids(&c, &h, "haystackmarker").await.contains(&id),
        "a matching search should return the uploaded map"
    );
    // ...a disjoint query does not.
    assert!(
        !search_ids(&c, &h, "zzqxjjwwknomatchxyz")
            .await
            .contains(&id),
        "a non-matching search must not return the uploaded map"
    );
}

/// The four time-window bounds arrive from the client in **milliseconds** but the
/// DB stores times in **seconds**, so `search_cache` divides each by 1000 before
/// binding it as a SQL bound. This pins that conversion in BOTH query branches
/// (empty-query and keyword) against `/`→`*` and `/`→`%` mutations, by choosing
/// bounds where the correct `/1000` includes/excludes the uploaded map but the
/// mutated arithmetic flips it. The map's `uploaded_time` is `now()` and its
/// `modified_time` is 1_700_000_000 s (from the upload's `last_modified`); both sit
/// between 1e6 s and 2e9 s, which the crafted bounds below rely on.
#[tokio::test]
async fn search_time_bounds_divide_millis_to_seconds() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "timeboundowner").await;
    let id = upload_map(&c, &h, Some(&owner), "timeboundmarker.scx").await;

    // (extra query params) -> whether the map should still be returned.
    let cases: &[(&str, bool)] = &[
        // Default bounds: the map is in range → returned. A `%` mutation collapses a
        // large "before" bound to ~0 (`n*1000` ms ends in 000, so `% 1000 == 0`),
        // excluding everything — so this case also guards the before-bound `%`.
        ("", true),
        // Upper ("before") bounds: correct /1000 puts the map ABOVE a tiny
        // 1e9 ms (= 1e6 s) cap → excluded; `*1000` balloons the cap → wrongly kept.
        ("time_uploaded_before=1000000000", false),
        ("last_modified_before=1000000000", false),
        // Lower ("after") bounds, the `*` side: correct /1000 leaves the map ABOVE a
        // tiny 1e9 ms floor → kept; `*1000` lifts the floor past the map → dropped.
        ("time_uploaded_after=1000000000", true),
        ("last_modified_after=1000000000", true),
        // Lower ("after") bounds, the `%` side: a huge 2e12 ms (= 2e9 s) floor is
        // above the map → excluded; `% 1000 == 0` would drop the floor → wrongly kept.
        ("time_uploaded_after=2000000000000", false),
        ("last_modified_after=2000000000000", false),
    ];

    // Both the empty-query branch (lines 106-109) and the keyword branch (191-194)
    // build the same bounds; run every case through each.
    for query in ["", "timeboundmarker"] {
        for (params, expect_present) in cases {
            let url = h.url(&format!("/api/uiv2/search/{query}?{params}"));
            let resp = c.get(&url).send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "search {url}");
            let present = json_body(resp).await["maps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"].as_str() == Some(id.as_str()));
            assert_eq!(
                present, *expect_present,
                "query={query:?} params={params:?}: expected map present = {expect_present}"
            );
        }
    }
}

/// The two name sorts each run in both directions. `search_accepts_every_sort_order`
/// only proves the four orderings are accepted and the SQL executes; this pins which
/// way round each one actually sorts, so swapping an `asc` for a `desc` fails here.
///
/// Two different maps, so the scenario names differ too. The expected orders are
/// spelled out rather than computed, because Postgres decides them under the
/// database's collation and Rust's own `sort()` disagrees: the collation orders
/// "| iCCup | Fighting Spirit 1.3" before "LotR: ..." (the leading punctuation does
/// not count, so it compares as "iCCup" vs "LotR"), while a bytewise sort puts the
/// `|` (0x7C) last. The filenames are ours and carry no punctuation, so those sort
/// the same either way.
#[tokio::test]
async fn name_sorts_run_in_both_directions() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "namesortowner").await;

    upload_map(&c, &h, Some(&owner), "zzzlast.scx").await;
    upload_fixture(
        &c,
        &h,
        Some(&owner),
        "aaafirst.scx",
        FIGHTING_SPIRIT_SHA256,
        FIGHTING_SPIRIT_LEN,
    )
    .await;

    let column = |sort: &'static str, field: &'static str| {
        let (c, h) = (&c, &h);
        async move {
            let body = json_body(
                c.get(h.url(&format!("/api/uiv2/search?sort={sort}")))
                    .send()
                    .await
                    .unwrap(),
            )
            .await;
            body["maps"]
                .as_array()
                .unwrap_or_else(|| panic!("search sort={sort} returned no maps array: {body}"))
                .iter()
                .map(|m| m[field].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };

    let by_scenario = [
        "| iCCup | Fighting Spirit 1.3",
        "LotR: The March of Sauron II V4.3",
    ];
    let by_filename = ["aaafirst.scx", "zzzlast.scx"];

    for (field, asc, desc, ascending) in [
        ("scenario_name", "scenario", "scenariodesc", by_scenario),
        ("filename", "filename", "filenamedesc", by_filename),
    ] {
        assert_eq!(
            column(asc, field).await,
            ascending,
            "sort={asc} is ascending by {field}"
        );

        let descending: Vec<&str> = ascending.iter().rev().copied().collect();
        assert_eq!(
            column(desc, field).await,
            descending,
            "sort={desc} is descending by {field}"
        );
    }
}

/// A search result is a row per known filename rather than per map: the same
/// bytes uploaded under two filenames are one map, listed twice, and each row
/// carries the time of *its* file instead of one time smeared across the map.
///
/// Also pins `total_results` as a count of rows rather than of maps, and the keyword
/// branch's filename filter: a query that matched a filename lists only the
/// filenames it matched, not the map's other ones. The two filenames below share no
/// substring, so trigram matching cannot reach across them and the filter's effect
/// is unambiguous.
#[tokio::test]
async fn search_returns_a_row_per_filename() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "perfilenameowner").await;

    let bytes = sample_map().await.to_vec();
    let first = upload_bytes_at(
        &c,
        &h,
        Some(&owner),
        "aardvarkzzz.scx",
        MAP_SHA256,
        bytes.clone(),
        1_000_000_000_000,
    )
    .await;
    let second = upload_bytes_at(
        &c,
        &h,
        Some(&owner),
        "quixotry.scm",
        MAP_SHA256,
        bytes,
        1_600_000_000_000,
    )
    .await;
    assert_eq!(first, second, "the same bytes are one map, not two");

    // Empty-query branch: this database holds exactly the one map, so both of its
    // filenames are the whole result set.
    let body = json_body(c.get(h.url("/api/uiv2/search")).send().await.unwrap()).await;
    assert_eq!(
        body["total_results"], 2,
        "one row per filename, not per map"
    );

    let mut rows: Vec<(String, String, i64)> = body["maps"]
        .as_array()
        .unwrap_or_else(|| panic!("search returned no maps array: {body}"))
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap().to_string(),
                m["filename"].as_str().unwrap().to_string(),
                m["last_modified"].as_i64().unwrap(),
            )
        })
        .collect();
    rows.sort();

    assert_eq!(
        rows,
        vec![
            (first.clone(), "aardvarkzzz.scx".to_string(), 1_000_000_000),
            (first.clone(), "quixotry.scm".to_string(), 1_600_000_000),
        ],
        "each row names one file and reports that file's own modified time"
    );

    // Sorting is per row, so it can order one map's filenames against each other.
    // `filename` is alphabetical; `lastmodifiednew` puts the newer file first, and
    // the two disagree here, so neither assertion can pass by accident.
    let filenames_sorted_by = |sort: &'static str| {
        let (c, h) = (&c, &h);
        async move {
            let body = json_body(
                c.get(h.url(&format!("/api/uiv2/search?sort={sort}")))
                    .send()
                    .await
                    .unwrap(),
            )
            .await;
            body["maps"]
                .as_array()
                .unwrap_or_else(|| panic!("search sort={sort} returned no maps array: {body}"))
                .iter()
                .map(|m| m["filename"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        filenames_sorted_by("filename").await,
        vec!["aardvarkzzz.scx", "quixotry.scm"],
        "sort=filename orders a map's rows alphabetically by filename"
    );
    assert_eq!(
        filenames_sorted_by("filenamedesc").await,
        vec!["quixotry.scm", "aardvarkzzz.scx"],
        "sort=filenamedesc reverses it"
    );
    assert_eq!(
        filenames_sorted_by("lastmodifiednew").await,
        vec!["quixotry.scm", "aardvarkzzz.scx"],
        "sort=lastmodifiednew orders by each row's own file time"
    );

    // Keyword branch: matching one filename must not drag the other one in.
    let body = json_body(
        c.get(h.url("/api/uiv2/search/aardvarkzzz"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let filenames: Vec<&str> = body["maps"]
        .as_array()
        .unwrap_or_else(|| panic!("search returned no maps array: {body}"))
        .iter()
        .map(|m| m["filename"].as_str().unwrap())
        .collect();
    assert_eq!(
        filenames,
        vec!["aardvarkzzz.scx"],
        "a filename match lists only the filenames that matched"
    );
}

/// The `mapfilename` fallback arm: maps imported before `filenames2` existed have
/// their names only in `mapfilename`, and the search has to fall back to it.
///
/// An upload writes both tables (`bulkupload::insert_map`), so the arm only fires
/// for rows that predate `filenames2` -- production still has a few thousand of
/// them, and no upload the suite can perform will produce one. This builds the
/// legacy shape by hand: extra `mapfilename` names, no `filenames2` rows at all,
/// and a `stringmap2` file_names entry for one of the added names so the keyword
/// branch has something to match on.
///
/// Both branches matter here. The empty-query branch takes every fallback name;
/// the keyword branch has to apply the matched-filename filter to them, which is
/// the one place the filter is evaluated against `mapfilename` rather than
/// `filenames2`.
#[tokio::test]
async fn search_falls_back_to_mapfilename_when_filenames2_is_empty() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "legacynameowner").await;

    let web_id = upload_map(&c, &h, Some(&owner), "legacyuploadname.scx").await;
    let id = map_internal_id(&c, &h, &web_id).await;

    // Rewrite this map into the pre-filenames2 shape. The `stringmap2` row is what
    // the keyword branch searches; `mapfilename` is what the fallback arm reads.
    h.db_execute(&format!(
        "delete from filenames2 where map_id = {id};
         insert into filename (filename)
              values ('legacyalpha.scx'), ('legacybravo.scx')
         on conflict (filename) do nothing;
         insert into mapfilename (map, filename)
              select {id}, f.id from filename f
               where f.filename in ('legacyalpha.scx', 'legacybravo.scx');
         insert into stringmap2 (map, data, file_names) values ({id}, 'legacyalpha.scx', true)
         on conflict (map, data) do update set file_names = true;"
    ))
    .await;

    // Every search below runs *after* the rewrite: the harness runs in prod mode,
    // where a result is cached for an hour, so searching beforehand would answer
    // from a pre-rewrite entry.

    // Empty-query branch: this database holds the one map, and the fallback arm
    // supplies both of its legacy names.
    let body = json_body(c.get(h.url("/api/uiv2/search")).send().await.unwrap()).await;
    let mut filenames: Vec<&str> = body["maps"]
        .as_array()
        .unwrap_or_else(|| panic!("search returned no maps array: {body}"))
        .iter()
        .map(|m| m["filename"].as_str().unwrap())
        .collect();
    filenames.sort_unstable();
    assert_eq!(
        filenames,
        vec![
            "legacyalpha.scx",
            "legacybravo.scx",
            // The upload wrote this one to `mapfilename` too, so dropping the
            // map's `filenames2` rows leaves all three names on the legacy path.
            "legacyuploadname.scx",
        ],
        "a map with no filenames2 rows is listed under every one of its mapfilename names"
    );

    // Keyword branch: the matched-filename filter has to narrow the fallback arm
    // too, so the name that did not match must not come along.
    let body = json_body(
        c.get(h.url("/api/uiv2/search/legacyalpha"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let filenames: Vec<&str> = body["maps"]
        .as_array()
        .unwrap_or_else(|| panic!("search returned no maps array: {body}"))
        .iter()
        .map(|m| m["filename"].as_str().unwrap())
        .collect();
    assert_eq!(
        filenames,
        vec!["legacyalpha.scx"],
        "the fallback arm lists only the filenames the query matched"
    );
}

/// A search result's `last_modified` is the time of the row's own filename (from
/// `filenames2`), falling back to the map-wide `min(filetime.modified_time)`. With
/// neither, both query branches report the sentinel `-1` rather than a real
/// timestamp. Nothing else in the suite ever sees a map without a file time (upload
/// always writes both rows), so this deletes them to reach the NULL case, and
/// asserts the sentinel's *sign* — the whole point of it — alongside a control map
/// that still carries its uploaded time.
#[tokio::test]
async fn search_reports_unknown_modified_time_as_minus_one() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "filetimeowner").await;

    // Two different fixtures: the same bytes would dedup into a single map row.
    let kept = upload_map(&c, &h, Some(&owner), "filetimekeepmarker.scx").await;
    let missing = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "filetimedropmarker.scx",
        FIGHTING_SPIRIT_SHA256,
        FIGHTING_SPIRIT_LEN,
    )
    .await;

    let missing_internal = map_internal_id(&c, &h, &missing).await;
    // Both sources, or the surviving one still supplies a time.
    h.db_execute(&format!(
        "delete from filetime where map = {missing_internal}"
    ))
    .await;
    h.db_execute(&format!(
        "delete from filenames2 where map_id = {missing_internal}"
    ))
    .await;

    // Every search below runs *after* the delete: the harness runs in prod mode,
    // where a search result is cached for an hour, so searching the same query
    // beforehand would answer these from a pre-delete cache entry.

    // Empty-query branch — one search covers both maps.
    assert_eq!(
        search_last_modified(&c, &h, "/api/uiv2/search", &kept).await,
        1_700_000_000,
        "the upload's last_modified (ms) is reported back in seconds"
    );
    assert_eq!(
        search_last_modified(&c, &h, "/api/uiv2/search", &missing).await,
        -1,
        "a map with no time from either source reports the -1 sentinel"
    );

    // Keyword branch — one search per map, so each has its own cache key.
    assert_eq!(
        search_last_modified(&c, &h, "/api/uiv2/search/filetimekeepmarker", &kept).await,
        1_700_000_000,
        "the upload's last_modified (ms) is reported back in seconds"
    );
    assert_eq!(
        search_last_modified(&c, &h, "/api/uiv2/search/filetimedropmarker", &missing).await,
        -1,
        "a map with no time from either source reports the -1 sentinel"
    );
}

/// The seven CHK endpoints all serve, purely from Postgres, the map parsed at
/// upload — no gsfs/Backblaze needed. Covers the JSON views (strings, riff chunks,
/// section object, trig/mbrf/eups arrays) and the raw `download_chk`, whose bytes
/// re-hash to the requested hash. Also pins the app's "missing → 500" behavior.
#[tokio::test]
async fn chk_endpoints_serve_the_parsed_map() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "chkowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2echk.scx").await;

    // strings: a non-empty JSON array of the map's scenario strings.
    let strings = json_body(
        c.get(h.url(&format!("/api/chk/strings/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        strings.as_array().is_some_and(|a| !a.is_empty()),
        "strings is a non-empty array: {strings}"
    );

    // riff_chunks: metadata objects (size + offset), no chunk bytes.
    let chunks = json_body(
        c.get(h.url(&format!("/api/chk/riff_chunks/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let arr = chunks.as_array().expect("riff_chunks is an array");
    assert!(!arr.is_empty(), "a real map has RIFF chunks");
    assert!(
        arr[0].get("size").is_some() && arr[0].get("offset").is_some(),
        "each chunk carries size + offset: {}",
        arr[0]
    );

    // json: section-keyed object that includes core sections and omits the ones
    // the serializer deliberately drops (TRIG/TILE/MTXM/ISOM).
    let sections = json_body(
        c.get(h.url(&format!("/api/chk/json/{id}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let obj = sections.as_object().expect("chk/json is an object");
    assert!(obj.contains_key("DIM"), "chk/json includes DIM: {sections}");
    for excluded in ["TRIG", "TILE", "MTXM", "ISOM"] {
        assert!(!obj.contains_key(excluded), "chk/json omits {excluded}");
    }

    // trig / mbrf / eups are JSON arrays (typically empty for a normal map).
    for path in ["trig", "mbrf", "eups"] {
        let resp = c
            .get(h.url(&format!("/api/chk/{path}/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET chk/{path}");
        assert!(json_body(resp).await.is_array(), "chk/{path} is an array");
    }
    // The fixture is a normal map: no unit has an out-of-range owner (>12) or unit
    // id (>227), so the eups (extended-unit) set is empty. Pinning it empty catches
    // a widened comparison (`>`→`<`) that would sweep in ordinary units.
    assert_eq!(
        json_body(
            c.get(h.url(&format!("/api/chk/eups/{id}")))
                .send()
                .await
                .unwrap()
        )
        .await,
        serde_json::json!([]),
        "a normal map has no extended-unit placements"
    );

    // download_chk: raw bytes whose sha256 reproduces the requested hash.
    let internal_id = map_internal_id(&c, &h, &id).await;
    let chkhash = h
        .db_text("select chkblob from map where id = $1", internal_id)
        .await;
    let resp = c
        .get(h.url(&format!("/api/chk/{chkhash}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "download_chk is 200");
    assert_eq!(
        resp.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/octet-stream")
    );
    let bytes = resp.bytes().await.unwrap();
    use sha2::{Digest, Sha256};
    let rehash = format!("{:x}", Sha256::digest(&bytes));
    assert_eq!(
        rehash, chkhash,
        "download_chk body re-hashes to the requested chk hash"
    );

    // An unknown chk hash is a 404 — the same answer the access gate gives for a
    // blackholed chk, so the two cannot be told apart.
    assert_eq!(
        c.get(h.url("/api/chk/deadbeefnope"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "an unknown chk hash is a 404"
    );
}

/// `GET /api/chk/eups/{id}` returns the placed units that are "extended" — owner
/// out of 0..=11 (`owner > 12`) OR unit id out of 0..=227 (`unit_id > 227`). Normal
/// maps have none (pinned empty in `chk_endpoints_serve_the_parsed_map`), so the two
/// `>` comparisons in the filter go untested there. These EUP fixtures each populate
/// exactly one side of the `||`: the counts (39 owner-side, 7 unit-id-side) pin both
/// comparisons — a `>`→`==` collapse on either would drop that fixture's whole set.
#[tokio::test]
async fn chk_eups_lists_extended_unit_placements() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "eupowner").await;

    // Owner-extended (owner > 12, unit_id <= 227): 39 placements.
    let poker = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "poker_defense.scx",
        POKER_DEFENSE_SHA256,
        POKER_DEFENSE_LEN,
    )
    .await;
    let eups = json_body(
        c.get(h.url(&format!("/api/chk/eups/{poker}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        eups.as_array().map(Vec::len),
        Some(39),
        "the owner-extended EUP map lists 39 extended placements, got {eups}"
    );

    // Unit-id-extended (unit_id > 227, owner in range): 7 placements.
    let untitled = upload_fixture(
        &c,
        &h,
        Some(&owner),
        "untitled_eup.scx",
        UNTITLED_EUP_SHA256,
        UNTITLED_EUP_LEN,
    )
    .await;
    let eups = json_body(
        c.get(h.url(&format!("/api/chk/eups/{untitled}")))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        eups.as_array().map(Vec::len),
        Some(7),
        "the unit-id-extended EUP map lists 7 extended placements, got {eups}"
    );
}

/// The minimap image endpoints serve the PNG rendered synchronously at upload.
/// This also pins two deliberate cross-endpoint inconsistencies: an NSFW map
/// blocks anonymous callers with **403** on the uiv2 route but **401** on the core
/// route, and an unknown id is **404** on the chk-hash (access-checked) route but
/// **500** on the map-id (query_one) route. Finally it pins the cache policy: an
/// SFW minimap is `public` (CDN-cacheable), while an NSFW one served to its owner
/// is `private` so it can't leak through a shared cache.
#[tokio::test]
async fn minimap_endpoints_serve_png_and_gate_access() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "mmowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2eminimap.scx").await;
    let internal_id = map_internal_id(&c, &h, &id).await;
    let chkhash = h
        .db_text("select chkblob from map where id = $1", internal_id)
        .await;

    let is_png = |resp: &reqwest::Response| {
        resp.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            == Some("image/png")
    };
    let cache_control = |resp: &reqwest::Response| {
        resp.headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };

    // uiv2 minimap (keyed by map id): 200 PNG for an sfw map, anonymously.
    let resp = c
        .get(h.url(&format!("/api/uiv2/minimap/{id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "uiv2 minimap is 200");
    assert!(is_png(&resp), "uiv2 minimap is a PNG");

    // core minimap + resized (keyed by chk hash): 200 PNG, and — being SFW —
    // shared-cacheable (`public`) so the CDN can serve them.
    for path in [
        format!("/api/minimap/{chkhash}"),
        format!("/api/minimap_resized/{chkhash}"),
    ] {
        let resp = c.get(h.url(&path)).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
        assert!(is_png(&resp), "{path} is a PNG");
        assert!(
            cache_control(&resp).is_some_and(|v| v.contains("public")),
            "an SFW minimap must be public-cacheable, {path} got {:?}",
            cache_control(&resp)
        );
    }

    // Unknown id: 404 on the access-checked chk route, 500 on the query_one route.
    assert_eq!(
        c.get(h.url("/api/minimap/deadbeefnope"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "unknown chk hash is a 404"
    );
    assert_eq!(
        c.get(h.url("/api/uiv2/minimap/9999999"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "unknown map id is a 500"
    );

    // Flag the map NSFW; anonymous access now diverges by endpoint family.
    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/nsfw")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        c.get(h.url(&format!("/api/uiv2/minimap/{id}")))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "uiv2 minimap blocks anonymous NSFW with 403"
    );
    assert_eq!(
        c.get(h.url(&format!("/api/minimap/{chkhash}")))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED,
        "core minimap blocks anonymous NSFW with 401"
    );

    // The NSFW minimap is still served to its logged-in owner, but must be
    // `private` — never `public` — so a shared CDN can't cache it and serve it on
    // to anonymous viewers past the gate.
    let resp = c
        .get(h.url(&format!("/api/minimap/{chkhash}")))
        .header("cookie", owner.cookie())
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "owner still gets the NSFW minimap"
    );
    let cc = cache_control(&resp);
    assert!(
        cc.as_deref().is_some_and(|v| v.contains("private"))
            && !cc.as_deref().is_some_and(|v| v.contains("public")),
        "an NSFW minimap served to its owner must be private, not public; got {cc:?}"
    );

    // Same guarantee on the uiv2 (map-id) route, which serves NSFW to any logged-in
    // caller: private, never public. This also pins the `nsfw || blackholed`
    // restricted flag in uiv2::get_minimap — under `&&` an NSFW-only map would flip
    // to public.
    let resp = c
        .get(h.url(&format!("/api/uiv2/minimap/{id}")))
        .header("cookie", owner.cookie())
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "logged-in caller gets the NSFW uiv2 minimap"
    );
    let cc = cache_control(&resp);
    assert!(
        cc.as_deref().is_some_and(|v| v.contains("private"))
            && !cc.as_deref().is_some_and(|v| v.contains("public")),
        "the NSFW uiv2 minimap must be private, not public; got {cc:?}"
    );
}

/// The search-result popup returns the scenario name plus a base64 PNG minimap
/// with a 60s cacheable header; an NSFW map blocks anonymous callers (401).
#[tokio::test]
async fn search_result_popup_returns_scenario_and_minimap() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "popupowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2epopup.scx").await;

    let resp = c
        .get(h.url(&format!("/api/search_result_popup/{id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=60, immutable")
    );
    let body = json_body(resp).await;
    assert!(
        body["scenario"].is_string(),
        "popup carries the scenario name: {body}"
    );
    assert!(
        body["minimap"].as_str().is_some_and(|m| !m.is_empty()),
        "popup carries a non-empty base64 minimap"
    );

    // Flag NSFW → the anonymous popup is 401.
    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/nsfw")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        c.get(h.url(&format!("/api/search_result_popup/{id}")))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED,
        "anonymous popup for an NSFW map is 401"
    );
}

/// Blackholing a map hides it from everyone except the admin: anonymous, a
/// logged-in non-owner, *and the uploader* all 404 on the details, the SSR page
/// and the popup. It is a moderation action, so the uploader is deliberately not
/// exempt — that is what makes it stronger than the NSFW gate, which only blocks
/// anonymous users. (The admin exemption is covered by the unit tests in
/// `access`; e2e can't easily register the specific admin account id.)
#[tokio::test]
async fn blackholed_map_is_hidden_from_everyone_but_admin() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "bhowner").await;
    let intruder = register(&c, &h, "bhintruder").await;
    let id = upload_map(&c, &h, Some(&owner), "e2eblackhole.scx").await;

    // Visible to an anonymous client before blackholing.
    assert_eq!(
        c.get(h.url(&format!("/api/uiv2/map_info/{id}")))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // The owner blackholes it.
    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/blackholed")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Anonymous, a logged-in non-owner, and the uploader all get 404 across every
    // surface. The uploader is in this list on purpose: a moderated map must not
    // stay visible to the person who uploaded it.
    for (label, cookie) in [
        ("anonymous", None),
        ("non-owner", Some(intruder.cookie())),
        ("the uploader", Some(owner.cookie())),
    ] {
        for path in [
            format!("/api/uiv2/map_info/{id}"),
            format!("/map/{id}"),
            format!("/api/search_result_popup/{id}"),
        ] {
            let mut req = c.get(h.url(&path));
            if let Some(ck) = &cookie {
                req = req.header("cookie", ck.clone());
            }
            assert_eq!(
                req.send().await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{label} is 404 on {path}"
            );
        }
    }
}

/// With a matching map present, the random endpoints return that map's web id as a
/// bare JSON string (never an HTTP redirect); an unknown sort is a 500.
#[tokio::test]
async fn random_returns_a_matching_map_id() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "randowner").await;
    // Distinctive filename token so the query-scoped random matches deterministically.
    let id = upload_map(&c, &h, Some(&owner), "e2erandommarker.scx").await;

    // It's the only (non-NSFW) map, so random must return exactly it, as a string.
    let body = json_body(c.get(h.url("/api/uiv2/random")).send().await.unwrap()).await;
    assert_eq!(
        body,
        serde_json::json!(id),
        "random returns the map's web id as a JSON string"
    );

    // Query-scoped random over a token in the filename returns the same map.
    let body = json_body(
        c.get(h.url("/api/uiv2/random/e2erandommarker"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body, serde_json::json!(id));

    // An unknown sort value is a 500.
    assert_eq!(
        c.get(h.url("/api/uiv2/random?sort=bogus"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "an unknown sort is a 500"
    );
}

/// The read-only landing-page endpoints each run one query and JSON-encode the
/// rows: `/api/uiv2/{featured,last_viewed,last_downloaded,last_uploaded}_maps`,
/// `most_{viewed,downloaded}_maps`, and `last_uploaded_replays`. A whole-body
/// mutation (`-> Ok(Json(vec![]))`) survives unless a test proves the endpoint
/// returns real rows, so we arrange for one map to satisfy every query and assert
/// each endpoint surfaces it.
///
/// One uploaded map, made to qualify for all of them: viewing it (via `map_info`)
/// sets `last_viewed`; the rest need state no HTTP route creates, seeded directly —
/// a `last_downloaded` timestamp, a `featuredmaps` row, and a `replay` joined to
/// the map by chk hash.
#[tokio::test]
async fn landing_endpoints_surface_maps_and_replays() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "landingowner").await;
    let id = upload_map(&c, &h, Some(&owner), "e2elanding.scx").await;
    let internal = map_internal_id(&c, &h, &id).await;

    // View it once so `last_viewed` (and the view count) is populated.
    let resp = c
        .get(h.url(&format!("/api/uiv2/map_info/{id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "map_info view");

    // Seed the state no HTTP route creates: a download timestamp, a featured-map
    // entry, and a replay whose chk hash matches the map (so the replay↔map join in
    // last_uploaded_replays succeeds).
    let chkblob = h
        .db_text("select chkblob from map where id = $1", internal)
        .await;
    h.db_execute(&format!(
        "update map set downloads = 42, last_downloaded = 1700000001 where id = {internal};
         insert into featuredmaps (map_id, rank) values ({internal}, 100);
         insert into replayblob (hash, data) values ('e2ereplayhash', '\\x00');
         insert into replay (id, hash, uploaded_by, uploaded_time, chkhash)
             values (1, 'e2ereplayhash', null, 1700000002, '{chkblob}');"
    ))
    .await;

    // Every map-returning endpoint should include our map by web id.
    for path in [
        "featured_maps",
        "last_viewed_maps",
        "last_downloaded_maps",
        "last_uploaded_maps",
        "most_viewed_maps",
        "most_downloaded_maps",
    ] {
        let resp = c
            .get(h.url(&format!("/api/uiv2/{path}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET /api/uiv2/{path}");
        let body = json_body(resp).await;
        let arr = body.as_array().expect("array body");
        assert!(
            arr.iter()
                .any(|m| m["map_id"].as_str() == Some(id.as_str())),
            "/api/uiv2/{path} should surface our map, got {body}"
        );
    }

    // The replay endpoint should surface the seeded replay, keyed to our map.
    let resp = c
        .get(h.url("/api/uiv2/last_uploaded_replays"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET last_uploaded_replays");
    let body = json_body(resp).await;
    let arr = body.as_array().expect("array body");
    assert!(
        arr.iter()
            .any(|r| r["map_id"].as_str() == Some(id.as_str())),
        "last_uploaded_replays should surface the replay for our map, got {body}"
    );
}

/// Every surface that can reach a map, probed against a blackholed one.
///
/// Blackholing is meant to be indistinguishable from deletion, so this is a list
/// of *all* the ways a map is addressable rather than a sample: by web id, by chk
/// hash, and by mapblob hash. It exists because the gate was previously applied
/// only to endpoints that render a page — the ones that return data (the chk
/// JSON, the units, and the map download itself) served a blackholed map in full.
///
/// Anything added to this list must 404; if a new per-map endpoint is added and
/// not gated, add it here and it will fail until it is.
fn every_map_surface(id: &str, chkhash: &str, mapblob: &str) -> Vec<String> {
    vec![
        format!("/api/uiv2/map_info/{id}"),
        format!("/map/{id}"),
        format!("/api/search_result_popup/{id}"),
        format!("/api/uiv2/minimap/{id}"),
        format!("/api/minimap/{chkhash}"),
        format!("/api/minimap_resized/{chkhash}"),
        format!("/api/uiv2/units/{id}"),
        format!("/api/uiv2/timestamps/{id}"),
        format!("/api/uiv2/replays/{id}"),
        format!("/api/uiv2/filenames/{id}"),
        format!("/api/uiv2/filenames2/{id}"),
        format!("/api/tags/{id}"),
        format!("/api/similar_maps/{id}"),
        format!("/api/flags/{id}/nsfw"),
        format!("/api/chk/strings/{id}"),
        format!("/api/chk/json/{id}"),
        format!("/api/chk/trig/{id}"),
        format!("/api/chk/mbrf/{id}"),
        format!("/api/chk/eups/{id}"),
        format!("/api/chk/riff_chunks/{id}"),
        format!("/api/chk/{chkhash}"),
        format!("/api/chk/{chkhash}/map_img"),
        format!("/api/maps/{mapblob}"),
    ]
}

#[tokio::test]
async fn blackholed_map_is_gone_from_every_surface() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "bhsurfowner").await;
    let intruder = register(&c, &h, "bhsurfintruder").await;
    let id = upload_map(&c, &h, Some(&owner), "e2ebhsurface.scx").await;
    let internal = map_internal_id(&c, &h, &id).await;
    let chkhash = h
        .db_text("select chkblob from map where id = $1", internal)
        .await;
    let mapblob = h
        .db_text("select mapblob2 from map where id = $1", internal)
        .await;

    // Before blackholing, the blob route must serve the map. This is the only
    // thing pinning the access gate open: a gate stuck on "hidden" would 404
    // here and otherwise look identical to a correctly blackholed map on every
    // other assertion in this test. Wait for the pumper first, or a download
    // that races it 404s for the honest reason that the blob isn't stored yet.
    wait_for_backblaze_mapblob(&h).await;
    let ungated = c
        .get(h.url(&format!("/api/maps/{mapblob}")))
        .send()
        .await
        .unwrap();
    assert_eq!(
        ungated.status(),
        StatusCode::OK,
        "a map that is not blackholed must get past the blob gate"
    );

    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/blackholed")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // The uploader is in this list on purpose: a moderated map must not stay
    // visible to the person who uploaded it.
    for (label, cookie) in [
        ("anonymous", None),
        ("non-owner", Some(intruder.cookie())),
        ("the uploader", Some(owner.cookie())),
    ] {
        for path in every_map_surface(&id, &chkhash, &mapblob) {
            let mut req = c.get(h.url(&path));
            if let Some(ck) = &cookie {
                req = req.header("cookie", ck.clone());
            }
            let resp = req.send().await.unwrap();
            let status = resp.status();
            let len = resp.bytes().await.map(|b| b.len()).unwrap_or(0);
            assert_eq!(status, StatusCode::NOT_FOUND, "{label} on {path}");
            assert_eq!(len, 0, "{label} got a non-empty body from {path}");
        }
    }
}

/// The admin exemption, which only became testable once privilege moved out of a
/// compiled-in account id and into `account.role`: an account granted `admin`
/// still sees a blackholed map on the surfaces that serve one.
#[tokio::test]
async fn admin_still_sees_a_blackholed_map() {
    let h = Harness::start().await;
    let c = client();
    let owner = register(&c, &h, "bhadminowner").await;
    let admin = register(&c, &h, "bhadmin").await;
    let id = upload_map(&c, &h, Some(&owner), "e2ebhadmin.scx").await;

    h.db_execute(&format!(
        "update account set role = 'admin' where username = '{}';",
        admin.username
    ))
    .await;

    assert_eq!(
        c.post(h.url(&format!("/api/flags/{id}/blackholed")))
            .header("cookie", owner.cookie())
            .header("content-type", "application/json")
            .body("true")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Sanity: the grant is what makes the difference, so the same requests must
    // 404 without it (covered exhaustively by the sibling test) and 200 with it.
    for path in [
        format!("/api/uiv2/map_info/{id}"),
        format!("/api/chk/strings/{id}"),
        format!("/api/uiv2/timestamps/{id}"),
        format!("/api/tags/{id}"),
    ] {
        assert_eq!(
            c.get(h.url(&path))
                .header("cookie", admin.cookie())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK,
            "an admin should still see {path}"
        );
    }
}
