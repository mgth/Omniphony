//! Dump the schema of the options the standalone renderer's host declares
//! (audio output, latency loop, live input) as JSON on stdout.
//!
//! To read by hand: `tests/options_schema_contract.rs` checks the same schema,
//! and the core's (`renderer`'s `dump_options_schema`), against the Studio's
//! texts.

fn main() {
    println!("{}", host_audio::host_options_schema_json());
}
