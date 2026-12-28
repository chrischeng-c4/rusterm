//! Whether the `claude` of a tab sends its requests somewhere that the call of
//! the judge would not (#468).

use std::path::Path;

use crate::profiles::Binding;

/// Not written yet.
pub fn process_goes_elsewhere(_pid: u32, _folder: &Path, _binding: &Binding) -> bool {
    false
}
