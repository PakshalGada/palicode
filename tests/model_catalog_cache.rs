//! Integration coverage for the models.dev cache path.
//!
//! The cache is read on first use, so this test lives in its own integration
//! binary and sets the cache path before touching the catalog.

use palicode::model_catalog::{self, TokenUsage};
use serde_json::json;

#[test]
fn cached_models_drive_context_and_cost_accounting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("models.dev.json");
    let cache = json!({
        "source": "test",
        "fetched_at": 1_800_000_000,
        "models": [{
            "pattern": "acme/coder-9",
            "provider": "acme",
            "context": 999_000,
            "max_output": 42_000,
            "input": 1.0,
            "output": 2.0,
            "cache_read": 0.1,
            "cache_write": 1.5,
            "tools": true,
            "vision": true,
            "reasoning": true
        }]
    });
    std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();

    // SAFETY: this integration binary contains a single test, and it sets the
    // override before any catalog lookup initializes the process-wide lock.
    unsafe {
        std::env::set_var("PALICODE_MODELS_CACHE", &path);
    }

    let info = model_catalog::lookup("acme/coder-9").expect("cached model");
    assert_eq!(info.context, 999_000);
    assert_eq!(info.max_output, 42_000);
    assert!(info.vision && info.reasoning && info.tools);

    let usage = TokenUsage {
        input: 1_000_000,
        output: 1_000_000,
        cache_read: 0,
        cache_write: 0,
    };
    let cost = model_catalog::estimate_cost("acme/coder-9", usage, 0.0, 0.0);
    assert!((cost - 3.0).abs() < 1e-9, "got {cost}");
    assert!(model_catalog::format_pricing("acme/coder-9", 0.0, 0.0).contains("$1.00/M in"));
}
