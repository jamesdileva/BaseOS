// Cargo wrapper: executes the canonical repo text-integrity guard at
// `tests/repo_text_integrity.rs` (the virtual workspace root owns no test
// target of its own, so this package target includes it).

include!("../../../tests/repo_text_integrity.rs");
