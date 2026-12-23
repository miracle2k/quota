//! Offline model prices shipped with this build. The catalog uses provider
//! model IDs, independent of the local account readers in `providers`.

/// The complete document printed by `quota-cli prices --json`.
pub const JSON: &str = include_str!("../data/prices.json");

/// JSON Schema (draft 2020-12) for the bundled catalog.
pub const SCHEMA: &str = include_str!("../data/prices.schema.json");
