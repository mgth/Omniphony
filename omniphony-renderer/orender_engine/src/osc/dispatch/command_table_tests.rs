use super::*;

#[test]
fn the_engine_table_is_declared_in_the_contract_and_claimed_once() {
    let core = runtime_control::command_table::core_addresses;
    let found = runtime_control::command_table::problems(ENGINE_COMMANDS, &[&core]);
    assert!(found.is_empty(), "{found:#?}");
}
