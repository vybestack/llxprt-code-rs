//! Opt-in Docker lifecycle tests (#462/#463), gated on
//! `LLXPRT_ENV_DOCKER_TESTS=1`.

mod common;
#[path = "common/journeys.rs"]
mod journeys;

use common::Harness;

macro_rules! journey {
    ($name:ident, $tag:literal) => {
        #[test]
        fn $name() {
            if let Some(h) = Harness::new("docker", $tag) {
                journeys::$name(&h);
            }
        }
    };
}

journey!(replaced_volume, "rv");
journey!(replaced_pending_volume, "rp");
journey!(lifecycle, "l");
journey!(partial_cleanup_retry, "pr");
journey!(usage_and_limits, "u");
journey!(drift, "d");
journey!(invalid_inputs, "i");
journey!(binds_and_config, "b");
journey!(no_host_inheritance, "h");
