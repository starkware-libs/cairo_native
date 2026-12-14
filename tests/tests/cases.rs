use crate::common::{compare_inputless_program, run_native_starknet_contract, run_vm_contract};
use cairo_native::{starknet::DummySyscallHandler, utils::testing::load_contract};
use itertools::Itertools;
use pretty_assertions_sorted::assert_eq_sorted;
use starknet_types_core::felt::Felt;
use test_case::test_case;

// Test cases for programs without input, it checks the outputs are correct automatically.

// felt tests
#[test_case("programs/cases/felt_ops/add")]
#[test_case("programs/cases/felt_ops/sub")]
#[test_case("programs/cases/felt_ops/felt_is_zero")]
#[test_case("programs/cases/felt_ops/mul")]
#[test_case("programs/cases/felt_ops/negation")]
#[test_case("programs/cases/felt_ops/div")]
// generic tests
// Returns an unfinalized `EcState` — the only test exercising the `EcState` arm
// of `map_vm_values`.
#[test_case("programs/cases/ec_state_chain")]
#[test_case("programs/cases/fib_counter")]
#[test_case("programs/cases/fib_local")]
#[test_case("programs/cases/pedersen_hash")]
#[test_case("programs/cases/unwrap_non_zero")]
#[test_case("programs/cases/poseidon")]
#[test_case("programs/cases/panic_array")]
#[test_case("programs/cases/generic_fn_loop")]
// enums
#[test_case("programs/cases/enums/enum_init_c_style")]
#[test_case("programs/cases/enums/enum_init_empty")]
#[test_case("programs/cases/enums/enum_init_multiple")]
#[test_case("programs/cases/enums/enum_init_nested_c_style")]
#[test_case("programs/cases/enums/enum_init_nested_empty")]
#[test_case("programs/cases/enums/enum_init_nested_multiple")]
#[test_case("programs/cases/enums/enum_init_nested_single_scalar")]
#[test_case("programs/cases/enums/enum_init_nested_single_struct")]
#[test_case("programs/cases/enums/enum_init_nested_single_tuple")]
#[test_case("programs/cases/enums/enum_init_single_scalar")]
#[test_case("programs/cases/enums/enum_init_single_struct")]
#[test_case("programs/cases/enums/enum_init_single_tuple")]
#[test_case("programs/cases/enums/enum_init")]
#[test_case("programs/cases/enums/single_value")]
#[test_case("programs/cases/enums/enum_match")]
#[test_case("programs/cases/enums/enum_snapshot_match_a")]
#[test_case("programs/cases/enums/enum_snapshot_match_b")]
#[test_case("programs/cases/enums/enum_large_variants")]
// returns
#[test_case("programs/cases/returns/enums")]
#[test_case("programs/cases/returns/simple")]
#[test_case("programs/cases/returns/tuple")]
// dict
#[test_case("programs/cases/dict/insert_get")]
// uint
#[test_case("programs/cases/uint/compare")]
#[test_case("programs/cases/uint/consts")]
#[test_case("programs/cases/uint/downcasts")]
#[test_case("programs/cases/uint/safe_divmod")]
#[test_case("programs/cases/uint/uint_addition")]
#[test_case("programs/cases/uint/uint_subtraction")]
#[test_case("programs/cases/uint/uint_try_from_felt")]
#[test_case("programs/cases/uint/upcasts")]
#[test_case("programs/cases/uint/wide_mul")]
#[test_case("programs/cases/uint/u512_safe_divmod_by_u256")]
// sint
#[test_case("programs/cases/sint/eq")]
#[test_case("programs/cases/sint/to_from_felt252")]
// sint8
#[test_case("programs/cases/sint/i8_diff")]
#[test_case("programs/cases/sint/i8_add_sub")]
#[test_case("programs/cases/sint/i8_wide_mul")]
// sint16
#[test_case("programs/cases/sint/i16_diff")]
#[test_case("programs/cases/sint/i16_add_sub")]
#[test_case("programs/cases/sint/i16_wide_mul")]
// sint32
#[test_case("programs/cases/sint/i32_diff")]
#[test_case("programs/cases/sint/i32_add_sub")]
#[test_case("programs/cases/sint/i32_wide_mul")]
// sint64
#[test_case("programs/cases/sint/i64_diff")]
#[test_case("programs/cases/sint/i64_add_sub")]
#[test_case("programs/cases/sint/i64_wide_mul")]
// sint128
#[test_case("programs/cases/sint/i128_diff")]
#[test_case("programs/cases/sint/i128_add_sub")]
// structs
#[test_case("programs/cases/structs/basic")]
#[test_case("programs/cases/structs/bigger")]
#[test_case("programs/cases/structs/enum_member")]
#[test_case("programs/cases/structs/nested")]
#[test_case("programs/cases/structs/struct_snapshot_deconstruct")]
// gas
#[test_case("programs/cases/gas/available_gas")]
// bool
#[test_case("programs/cases/bool/and")]
#[test_case("programs/cases/bool/eq")]
#[test_case("programs/cases/bool/not")]
#[test_case("programs/cases/bool/or")]
#[test_case("programs/cases/bool/to_felt252")]
#[test_case("programs/cases/bool/xor")]
// bitwise
#[test_case("programs/cases/bitwise/and")]
#[test_case("programs/cases/bitwise/or")]
#[test_case("programs/cases/bitwise/xor")]
// array
#[test_case("programs/cases/array/append")]
#[test_case("programs/cases/array/index_invalid")]
#[test_case("programs/cases/array/pop_front_invalid")]
#[test_case("programs/cases/array/pop_front_valid")]
#[test_case("programs/cases/array/slice")]
// nullable
#[test_case("programs/cases/nullable/nullable")]
// Programs copied from the cairo-vm
// https://github.com/lambdaclass/cairo-vm/tree/main/cairo_programs/cairo-1-programs
#[test_case("programs/cases/cairo_vm/array_append")]
#[test_case("programs/cases/cairo_vm/array_get")]
#[test_case("programs/cases/cairo_vm/array_integer_tuple")]
#[test_case("programs/cases/cairo_vm/bitwise")]
#[test_case("programs/cases/cairo_vm/bytes31_ret")]
#[test_case("programs/cases/cairo_vm/dict_with_struct")]
#[test_case("programs/cases/cairo_vm/dictionaries")]
#[test_case("programs/cases/cairo_vm/ecdsa_recover")]
#[test_case("programs/cases/cairo_vm/enum_flow")]
#[test_case("programs/cases/cairo_vm/enum_match")]
#[test_case("programs/cases/cairo_vm/factorial")]
#[test_case("programs/cases/cairo_vm/felt_dict")]
#[test_case("programs/cases/cairo_vm/felt_dict_squash")]
#[test_case("programs/cases/cairo_vm/felt_span")]
#[test_case("programs/cases/cairo_vm/fibonacci")]
#[test_case("programs/cases/cairo_vm/hello")]
#[test_case("programs/cases/cairo_vm/my_rectangle")]
#[test_case("programs/cases/cairo_vm/null_ret")]
#[test_case("programs/cases/cairo_vm/nullable_box_vec")]
#[test_case("programs/cases/cairo_vm/nullable_dict")]
#[test_case("programs/cases/cairo_vm/ops")]
#[test_case("programs/cases/cairo_vm/pedersen_example")]
#[test_case("programs/cases/cairo_vm/poseidon")]
#[test_case("programs/cases/cairo_vm/poseidon_pedersen")]
#[test_case("programs/cases/cairo_vm/primitive_types2")]
#[test_case("programs/cases/cairo_vm/print")]
#[test_case("programs/cases/cairo_vm/recursion")]
#[test_case("programs/cases/cairo_vm/sample")]
#[test_case("programs/cases/cairo_vm/short_string")]
#[test_case("programs/cases/cairo_vm/simple")]
#[test_case("programs/cases/cairo_vm/simple_struct")]
#[test_case("programs/cases/cairo_vm/struct_span_return")]
#[test_case("programs/cases/cairo_vm/tensor_new")]
#[test_case("programs/cases/brainfuck")]
// EVM related
#[test_case("programs/cases/stack")]
fn test_program_cases(program_path: &str) {
    compare_inputless_program(program_path)
}

// Contracts copied from the cairo-vm
// https://github.com/lambdaclass/cairo-vm/tree/main/cairo_programs/cairo-1-contracts
#[test_case("contracts/cairo_vm/alloc_segment.contract.json", &[])]
#[test_case("contracts/cairo_vm/assert_le_find_small_arcs.contract.json", &[])]
#[test_case("contracts/cairo_vm/dict_test.contract.json", &[])]
#[test_case("contracts/cairo_vm/divmod.contract.json", &[100, 10])]
#[test_case("contracts/cairo_vm/factorial.contract.json", &[10])]
#[test_case("contracts/cairo_vm/felt252_dict_entry_init.contract.json", &[])]
#[test_case("contracts/cairo_vm/felt252_dict_entry_update.contract.json", &[])]
#[test_case("contracts/cairo_vm/felt_252_dict.contract.json", &[])]
#[test_case("contracts/cairo_vm/fib.contract.json", &[10, 10, 10])]
#[test_case("contracts/cairo_vm/get_segment_arena_index.contract.json", &[])]
#[test_case("contracts/cairo_vm/init_squash_data.contract.json", &[10])]
#[test_case("contracts/cairo_vm/linear_split.contract.json", &[10])]
#[test_case("contracts/cairo_vm/should_skip_squash_loop.contract.json", &[])]
#[test_case("contracts/cairo_vm/less_than.contract.json", &[10])]
#[test_case("contracts/cairo_vm/u128_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u16_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u256_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u32_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u64_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u8_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/uint512_div_mod.contract.json", &[])]
#[test_case("contracts/cairo_vm/widemul128.contract.json", &[100, 100])]
#[test_case("contracts/cairo_vm/field_sqrt.contract.json", &[])]
#[test_case("contracts/cairo_vm/random_ec_point.contract.json", &[])]
#[test_case("contracts/cairo_vm/alloc_constant_size.contract.json", &[10, 10, 10])]
#[test_case("contracts/cairo_vm/heavy_blake2s.contract.json", &[])]
fn test_contract_cases(name: &str, args: &[u128]) {
    let args = args.iter().map(|&arg| arg.into()).collect_vec();

    let contract = load_contract(name);

    let entrypoint = contract
        .entry_points_by_type
        .external
        .first()
        .expect("contract should have at least one external entrypoint");

    let program = contract
        .extract_sierra_program(false)
        .expect("contract bytes should be a valid sierra program")
        .program;

    let native_result = run_native_starknet_contract(
        &program,
        entrypoint.function_idx,
        &args,
        DummySyscallHandler,
    );

    assert!(
        !native_result.failure_flag,
        "native contract execution failed"
    );

    let native_output = native_result.return_values;

    let vm_output = run_vm_contract(&contract, &entrypoint.selector, &args);

    assert_eq_sorted!(vm_output, native_output);
}

/// Test that the blake builtin counter accurately tracks the number of blake operations.
/// The heavy_blake2s contract calls blake2s_compress 6 times and blake2s_finalize once,
/// for a total of 7 blake operations.
#[test]
fn test_blake_builtin_counter() {
    let contract = load_contract("contracts/cairo_vm/heavy_blake2s.contract.json");

    let entrypoint = contract
        .entry_points_by_type
        .external
        .first()
        .expect("contract should have at least one external entrypoint");

    let program = contract
        .extract_sierra_program(false)
        .expect("contract bytes should be a valid sierra program")
        .program;

    let native_result =
        run_native_starknet_contract(&program, entrypoint.function_idx, &[], DummySyscallHandler);

    assert!(
        !native_result.failure_flag,
        "native contract execution failed"
    );

    // heavy_blake2s: 6 blake2s_compress + 1 blake2s_finalize = 7 blake operations
    assert_eq!(
        native_result.builtin_stats.blake, 7,
        "blake counter should be exactly 7 (6 compress + 1 finalize)"
    );
}

/// Hexadecimal form of `PRIME - 1`, the largest dictionary key.
const MAX_KEY: &str = "0x800000000000011000000000000000000000000000000000000000000000000";
/// Hexadecimal form of `PRIME - 2`.
const MAX_KEY_MINUS_1: &str = "0x800000000000010ffffffffffffffffffffffffffffffffffffffffffffffff";
/// Hexadecimal form of `2 ** 128`, the smallest key that takes the big key path of the squash.
const SMALLEST_BIG_KEY: &str = "0x100000000000000000000000000000000";

/// Run a contract with a VM resource table and compare the counted cost with the Cairo VM.
///
/// The function also checks that the table does not change the results of the contract.
fn assert_vm_resources(name: &str, args: &[Felt]) {
    use crate::common::run_vm_contract_resources;
    use cairo_native::{
        executor::AotContractExecutor, metadata::vm_resources::VmResourceTable, OptLevel,
    };

    let contract = load_contract(name);
    let entry_point = &contract.entry_points_by_type.external[0];
    let selector = Felt::from(&entry_point.selector);
    let extracted = contract.extract_sierra_program(false).unwrap();

    let run = |table: Option<VmResourceTable>| {
        let directory = tempfile::tempdir().unwrap();
        AotContractExecutor::compile_into_with_vm_resources(
            &extracted.program,
            &contract.entry_points_by_type,
            extracted.sierra_version,
            directory.path().join("contract"),
            OptLevel::Default,
            None,
            table,
        )
        .unwrap()
        .unwrap();
        let executor = AotContractExecutor::from_path(directory.path().join("contract"))
            .unwrap()
            .unwrap();
        let result = executor
            .run(selector, args, u64::MAX, None, DummySyscallHandler)
            .unwrap();
        (executor.has_vm_resources(), result)
    };

    let (plain_has_counters, plain) = run(None);
    assert!(!plain_has_counters);
    assert_eq!((plain.vm_steps, plain.vm_memory_holes), (0, 0));

    let table = match VmResourceTable::from_contract_class(&contract) {
        Ok(table) => table,
        Err(error) => panic!("{name}: no VM resource table: {error}"),
    };
    let (has_counters, counted) = run(Some(table));
    assert!(has_counters);
    assert_eq!(plain.return_values, counted.return_values);
    assert_eq!(plain.failure_flag, counted.failure_flag);
    assert_eq!(plain.remaining_gas, counted.remaining_gas);

    let vm = run_vm_contract_resources(&contract, &entry_point.selector, args);
    println!(
        "{name} {args:?}: native steps {} holes {}, VM {vm:?}",
        counted.vm_steps, counted.vm_memory_holes
    );
    assert_eq!(
        (
            counted.vm_steps,
            counted.vm_memory_holes,
            counted.failure_flag
        ),
        (vm.steps, vm.memory_holes, vm.failure_flag),
        "{name}: the counted cost is not the VM cost"
    );
}

/// Contracts that run with a VM resource table report the steps and the memory holes of the VM.
#[test_case("contracts/cairo_vm/alloc_segment.contract.json", &[])]
#[test_case("contracts/cairo_vm/assert_le_find_small_arcs.contract.json", &[])]
#[test_case("contracts/cairo_vm/dict_test.contract.json", &[])]
#[test_case("contracts/cairo_vm/divmod.contract.json", &[100, 10])]
#[test_case("contracts/cairo_vm/factorial.contract.json", &[10])]
#[test_case("contracts/cairo_vm/felt252_dict_entry_init.contract.json", &[])]
#[test_case("contracts/cairo_vm/felt252_dict_entry_update.contract.json", &[])]
#[test_case("contracts/cairo_vm/felt_252_dict.contract.json", &[])]
#[test_case("contracts/cairo_vm/fib.contract.json", &[10, 10, 10])]
#[test_case("contracts/cairo_vm/get_segment_arena_index.contract.json", &[])]
#[test_case("contracts/cairo_vm/init_squash_data.contract.json", &[10])]
#[test_case("contracts/cairo_vm/linear_split.contract.json", &[10])]
#[test_case("contracts/cairo_vm/should_skip_squash_loop.contract.json", &[])]
#[test_case("contracts/cairo_vm/less_than.contract.json", &[10])]
#[test_case("contracts/cairo_vm/u128_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u16_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u256_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u32_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u64_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/u8_sqrt.contract.json", &[100])]
#[test_case("contracts/cairo_vm/uint512_div_mod.contract.json", &[])]
#[test_case("contracts/cairo_vm/widemul128.contract.json", &[100, 100])]
#[test_case("contracts/cairo_vm/field_sqrt.contract.json", &[])]
#[test_case("contracts/cairo_vm/random_ec_point.contract.json", &[])]
#[test_case("contracts/cairo_vm/alloc_constant_size.contract.json", &[10, 10, 10])]
#[test_case("contracts/cairo_vm/heavy_blake2s.contract.json", &[])]
#[test_case("contracts/cairo_vm/dict_squash.contract.json", &[0]; "dict_squash_no_key")]
fn test_contract_vm_resources(name: &str, args: &[u128]) {
    let args = args.iter().map(|&arg| Felt::from(arg)).collect_vec();
    assert_vm_resources(name, &args);
}

/// The table of a class applies only to the CASM bytecode that the VM executes.
#[test]
fn test_vm_resources_require_the_executed_bytecode() {
    use cairo_lang_starknet_classes::casm_contract_class::CasmContractClass;
    use cairo_native::metadata::vm_resources::{VmResourceTable, VmResourcesError};

    let contract = load_contract("contracts/cairo_vm/fib.contract.json");
    let extracted = contract.extract_sierra_program(false).unwrap();
    let mut casm =
        CasmContractClass::from_contract_class(contract.clone(), extracted, false, usize::MAX)
            .unwrap();

    VmResourceTable::from_contract_class_for_casm(&contract, &casm)
        .expect("the table must accept the CASM class of the same compilation");

    casm.bytecode[0].value += 1u32;
    let error = VmResourceTable::from_contract_class_for_casm(&contract, &casm)
        .expect_err("the table must reject a CASM class with other bytecode");
    assert!(
        matches!(error, VmResourcesError::BytecodeMismatch),
        "unexpected error: {error}"
    );
}

/// The squash of a dictionary reports the VM cost for each path of the squash code.
///
/// The cases cover repeated accesses, keys that do not fit in 128 bits, and each of the three
/// arcs that the order check of two big keys can exclude.
#[test_case(&["5"]; "one small key")]
#[test_case(&["5", "7", "5", "5", "9", "7"]; "repeated small keys")]
#[test_case(&[SMALLEST_BIG_KEY]; "one big key")]
#[test_case(&[SMALLEST_BIG_KEY, "1"]; "last arc excluded")]
#[test_case(&[MAX_KEY, SMALLEST_BIG_KEY]; "middle arc excluded")]
#[test_case(&[MAX_KEY, MAX_KEY_MINUS_1]; "first arc excluded")]
#[test_case(&[MAX_KEY, "1", SMALLEST_BIG_KEY, MAX_KEY_MINUS_1, "1", MAX_KEY, "0", MAX_KEY]; "each arc with repeated keys")]
fn test_dict_squash_vm_resources(keys: &[&str]) {
    let mut args = vec![Felt::from(keys.len())];
    args.extend(keys.iter().map(|key| {
        if key.starts_with("0x") {
            Felt::from_hex_unchecked(key)
        } else {
            Felt::from_dec_str(key).unwrap()
        }
    }));
    assert_vm_resources("contracts/cairo_vm/dict_squash.contract.json", &args);
}
