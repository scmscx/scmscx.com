mod mpq;

#[cfg(test)]
mod test;

pub use mpq::get_chk_from_mpq_filename;
pub use mpq::get_chk_from_mpq_in_memory;

use bwblob::Chkblob;
use std::path::Path;

pub fn extract_chkblob(mapblob: &Path) -> anyhow::Result<Chkblob> {
    Ok(Chkblob::new(get_chk_from_mpq_filename(mapblob)?))
}
