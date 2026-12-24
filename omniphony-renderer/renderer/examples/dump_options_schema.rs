//! Dump the declared live-options schema as JSON on stdout.
//!
//! To read by hand: `host_audio/tests/options_schema_contract.rs` checks the
//! same schema against the Studio's texts — the contract check from
//! `docs/live-options-registry.md`.

fn main() {
    println!("{}", renderer::options::schema_json());
}
