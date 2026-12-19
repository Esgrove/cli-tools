//! Helpers shared by the unit tests of several Serato parser modules.

use proptest::test_runner::Config as ProptestConfig;

/// The property test configuration of the crate, which keeps failures as named unit tests
/// instead of persisted seed files, and honors `PROPTEST_CASES`.
pub fn proptest_config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}
