use boon::{Compiler, Schemas};
use quota_core::prices::{JSON, SCHEMA};
use serde_json::{json, Value};
use std::process::Command;

fn catalog() -> Value {
    serde_json::from_str(JSON).unwrap()
}

#[test]
fn json_is_the_complete_bundled_file_even_with_broken_account_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "[invalid").unwrap();
    for _ in 0..2 {
        let output = Command::new(env!("CARGO_BIN_EXE_quota-cli"))
            .args(["prices", "--json"])
            .env("QUOTA_CLI_CONFIG", &config)
            .env("QUOTA_CLI_DATA_DIR", dir.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, JSON.as_bytes());
    }
}

#[test]
fn prices_defaults_to_a_short_summary_and_rejects_usage_flags() {
    let cli = env!("CARGO_BIN_EXE_quota-cli");
    let output = Command::new(cli).arg("prices").output().unwrap();
    assert!(output.status.success());
    let summary = String::from_utf8(output.stdout).unwrap();
    let data = catalog();
    assert!(summary.contains(data["data_date"].as_str().unwrap()));
    assert!(summary.contains("prices --json"));
    let providers = data["providers"].as_object().unwrap();
    assert_eq!(summary.lines().count(), providers.len() + 2);
    for name in providers.keys() {
        assert!(summary.contains(name));
    }

    let invalid = Command::new(cli)
        .args(["prices", "--all"])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
}

#[test]
fn schema_validates_every_rate_date_and_source_and_allows_new_fields() {
    let mut compiler = Compiler::new();
    compiler.enable_format_assertions();
    let mut schemas = Schemas::new();
    let url = "file:///prices.schema.json";
    compiler
        .add_resource(url, serde_json::from_str(SCHEMA).unwrap())
        .unwrap();
    let schema = compiler.compile(url, &mut schemas).unwrap();
    let mut data = catalog();
    schemas
        .validate(&data, schema)
        .unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(data["schema_version"], 1);

    let path = "/providers/openai/models/gpt-6.2-sol";
    data.pointer_mut(path).unwrap()["future_field"] = json!(true);
    schemas.validate(&data, schema).unwrap();

    for (field, invalid) in [
        ("sources", json!([])),
        ("sources", json!(["not a URL"])),
        ("checked", json!("2026-02-30")),
        ("api_usd/standard/input", json!(-1)),
        ("long_context/above_input_tokens", json!(0)),
        ("credit_multipliers/fast", json!(0)),
    ] {
        let mut broken = data.clone();
        *broken.pointer_mut(&format!("{path}/{field}")).unwrap() = invalid;
        assert!(schemas.validate(&broken, schema).is_err(), "{field}");
    }
}

#[test]
fn dates_and_references_are_consistent_within_each_provider() {
    let data = catalog();
    let date = data["data_date"].as_str().unwrap();
    for provider in data["providers"].as_object().unwrap().values() {
        let models = provider["models"].as_object().unwrap();
        if let Some(aliases) = provider["model_aliases"].as_object() {
            for (alias, id) in aliases {
                assert!(!models.contains_key(alias));
                assert!(models.contains_key(id.as_str().unwrap()), "{alias}");
            }
        }
        for (id, model) in models {
            assert!(model["checked"].as_str().unwrap() <= date, "{id}");
            if let Some(keys) = model["promotions"].as_array() {
                for key in keys {
                    let promo = &provider["promotions"][key.as_str().unwrap()];
                    assert!(promo["checked"].as_str().unwrap() <= date, "{id}");
                    assert!(date <= promo["through"].as_str().unwrap(), "{id}");
                    assert!(
                        model["api_usd"]
                            .get(promo["speed"].as_str().unwrap())
                            .is_some(),
                        "{id}"
                    );
                }
            }
        }
    }
}

#[test]
fn openai_speeds_and_billing_units_are_independent() {
    let provider = &catalog()["providers"]["openai"];
    assert_eq!(provider["speed_aliases"]["priority"], "fast");
    let models = &provider["models"];
    let astra = &models["gpt-6.3-astra"];
    assert_eq!(
        astra["api_usd"]["standard"],
        json!({ "input": 8, "cached_input": 0.4, "output": 40 })
    );
    assert_eq!(astra["long_context"]["above_input_tokens"], 272000);
    assert_eq!(astra["long_context"]["api_usd"]["fast"]["output"], 120);
    assert!(astra["api_usd"].get("ultrafast").is_none());
    assert_eq!(astra["promotions"], json!(["business_fast"]));
    assert_eq!(
        provider["promotions"]["business_fast"]["through"],
        "2026-12-31"
    );

    let sol = &models["gpt-6.2-sol"];
    assert_eq!(sol["promotions"], json!(["business_fast", "ultrafast_6_2"]));
    assert_eq!(
        sol["long_context"]["api_usd"]["ultrafast"]["cached_input"],
        0.6
    );
    assert_eq!(sol["credit_multipliers"]["ultrafast"], 3);
    assert_eq!(sol["subscription_multipliers"]["ultrafast"], 6);
    assert_eq!(
        provider["promotions"]["ultrafast_6_2"]["through"],
        "2027-02-28"
    );
    let older = &models["gpt-6.1-sol"];
    assert_eq!(older["purchased_credits"]["cached_input"], 2.5);
    assert_eq!(older["credit_multipliers"]["fast"], 2);
    assert_eq!(older["subscription_multipliers"]["fast"], 2.5);
}

#[test]
fn older_openai_models_use_regular_prices_and_only_published_context_tiers() {
    let models = &catalog()["providers"]["openai"]["models"];
    let sol = &models["gpt-5.6-sol"];
    assert_eq!(
        sol["api_usd"]["standard"],
        json!({ "input": 5, "cached_input": 0.5, "output": 30 })
    );
    assert_eq!(
        sol["purchased_credits"],
        json!({ "input": 125, "cached_input": 12.5, "output": 750 })
    );
    assert_eq!(models["gpt-5.5"]["api_usd"]["fast"]["input"], 12.5);
    for id in ["gpt-5.5", "gpt-5.4"] {
        assert!(models[id]["long_context"]["api_usd"].get("fast").is_none());
    }
    assert_eq!(models["gpt-5.2"]["api_usd"]["fast"]["input"], 3.5);
    assert_eq!(models["gpt-5.1"]["api_usd"]["fast"]["input"], 2.5);
}

#[test]
fn claude_prices_keep_versioned_ids_and_model_specific_tiers() {
    let provider = &catalog()["providers"]["anthropic"];
    let models = &provider["models"];
    let aliases = &provider["model_aliases"];
    assert_eq!(aliases["claude-haiku-4-5"], "claude-haiku-4-5-20251001");
    for alias in ["default", "opus", "sonnet", "haiku", "fable", "mythos"] {
        assert!(models.get(alias).is_none() && aliases.get(alias).is_none());
    }
    let haiku = &models["claude-haiku-5-5"];
    assert_eq!(haiku["api_usd"]["standard"]["input"], 0.1);
    assert_eq!(haiku["long_context"]["above_input_tokens"], 100000);
    assert_eq!(
        haiku["long_context"]["api_usd"]["standard"],
        json!({ "input": 0.5, "cached_input": 0.05, "output": 2.5 })
    );
    let opus = &models["claude-opus-5-6"];
    assert_eq!(
        opus["api_usd"]["fast"],
        json!({ "input": 8, "cached_input": 0.4, "output": 40 })
    );
    assert!(opus["note"].as_str().unwrap().contains("Google Cloud"));
    assert!(opus.get("purchased_credits").is_none());
    assert!(models["claude-opus-4-8"]["api_usd"].get("fast").is_none());
    assert!(models["claude-sonnet-5-6"]["api_usd"].get("fast").is_none());
    assert_eq!(
        models["claude-fable-5-2"]["api_usd"]["standard"]["cached_input"],
        0.2
    );
}
