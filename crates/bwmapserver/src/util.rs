use bwmap::ParsedChk;

pub const SEED_MAP_ID: u8 = 97;

pub fn parse_map_id(s: &str) -> Result<i64, anyhow::Error> {
    if s.chars().all(|c| c.is_ascii_digit()) && s.len() < 8 {
        Ok(s.parse::<i64>()?)
    } else {
        bwcommon::get_db_id_from_web_id(s, SEED_MAP_ID)
    }
}

pub fn is_dev_mode() -> bool {
    std::env::var("DEV_MODE")
        .unwrap_or_else(|_| "false".to_string())
        .as_str()
        == "true"
}

pub(crate) fn sanitize_sc_string(s: &str) -> String {
    // split string by left or right marks

    let mut strings: Vec<_> = s.split(['\u{0012}', '\u{0013}']).collect();

    strings.sort_by_key(|x| std::cmp::Reverse(x.len()));

    if strings.is_empty() {
        String::new()
    } else {
        strings[0].chars().filter(|&x| x >= ' ').collect()
    }
}

/// The (scenario name, description) shown to users, extracted from a parsed CHK:
/// `sanitize_sc_string` applied, with the same placeholders the map pages use.
/// Used by the `/map` SSR handler.
pub(crate) fn scenario_and_description(parsed_chk: &ParsedChk) -> (String, String) {
    let Ok(sprp) = &parsed_chk.sprp else {
        return (
            "<<Could not get scenario name>>".to_owned(),
            "<<Could not get scenario description>>".to_owned(),
        );
    };

    let scenario = if sprp.scenario_name_string_number == 0 {
        "Untitled Scenario".to_string()
    } else if let Ok(s) = parsed_chk.get_string(sprp.scenario_name_string_number as usize) {
        sanitize_sc_string(s.as_str())
    } else {
        "<<Could not get scenario name>>".to_owned()
    };

    let description = if sprp.description_string_number == 0 {
        String::new()
    } else if let Ok(s) = parsed_chk.get_string(sprp.description_string_number as usize) {
        sanitize_sc_string(s.as_str())
    } else {
        "<<Could not get scenario description>>".to_owned()
    };

    (scenario, description)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_map_id_accepts_short_numeric() {
        // Fewer than 8 all-ASCII-digit chars → parsed as a raw DB id.
        assert_eq!(parse_map_id("0").unwrap(), 0);
        assert_eq!(parse_map_id("123").unwrap(), 123);
        assert_eq!(parse_map_id("1234567").unwrap(), 1_234_567);
    }

    #[test]
    fn parse_map_id_decodes_web_ids_roundtrip() {
        // An 8-char web id round-trips through the obfuscation scheme.
        for db_id in [0i64, 1, 42, 39807, (1 << 20) - 1] {
            let web = bwcommon::get_web_id_from_db_id(db_id, SEED_MAP_ID).unwrap();
            assert_eq!(web.len(), 8, "web ids are 8 chars");
            assert_eq!(
                parse_map_id(&web).unwrap(),
                db_id,
                "parse_map_id must decode web id {web} back to {db_id}"
            );
        }
    }

    #[test]
    fn parse_map_id_long_digit_string_is_treated_as_web_id() {
        // 8+ digits is NOT a raw id (the `s.len() < 8` guard); it's routed to the
        // web-id decoder, which rejects it (digits aren't all valid base32 chars,
        // or the checksum fails).
        assert!(parse_map_id("12345678").is_err());
    }

    #[test]
    fn parse_map_id_rejects_garbage() {
        assert!(parse_map_id("not-an-id").is_err());
        assert!(parse_map_id("").is_err());
    }

    #[test]
    fn sanitize_sc_string_picks_longest_segment_between_control_marks() {
        // \u{0012} and \u{0013} are the left/right alignment marks used to split.
        let s = "short\u{0012}the longest segment\u{0013}mid";
        assert_eq!(sanitize_sc_string(s), "the longest segment");
    }

    #[test]
    fn sanitize_sc_string_filters_control_chars() {
        // Characters below ' ' (0x20) are stripped from the chosen segment.
        let s = "ab\u{0001}c\u{0007}d";
        assert_eq!(sanitize_sc_string(s), "abcd");
    }

    #[test]
    fn sanitize_sc_string_empty() {
        assert_eq!(sanitize_sc_string(""), "");
    }

    #[test]
    fn is_dev_mode_reflects_env() {
        // `is_dev_mode` is a thin wrapper over the DEV_MODE env var; only the exact
        // string "true" enables it. Exercising the true branch is the one case the
        // E2E suite can't (it always runs with DEV_MODE removed → prod mode), so
        // without this a "-> false" mutation of the whole function goes unnoticed.
        // DEV_MODE isn't read by any other unit test, so mutating this process-global
        // for the duration of one test is safe.
        let prev = std::env::var("DEV_MODE").ok();

        std::env::set_var("DEV_MODE", "true");
        assert!(is_dev_mode(), "DEV_MODE=true enables dev mode");

        std::env::set_var("DEV_MODE", "false");
        assert!(!is_dev_mode(), "DEV_MODE=false is prod mode");

        std::env::set_var("DEV_MODE", "1");
        assert!(!is_dev_mode(), "only the literal \"true\" enables dev mode");

        std::env::remove_var("DEV_MODE");
        assert!(!is_dev_mode(), "an unset DEV_MODE is prod mode");

        match prev {
            Some(v) => std::env::set_var("DEV_MODE", v),
            None => std::env::remove_var("DEV_MODE"),
        }
    }
}
