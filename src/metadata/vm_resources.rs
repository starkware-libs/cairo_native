//! # VM resource table
//!
//! The Cairo VM reports two numbers for a contract call: the step count and the memory hole count.
//! This module computes both numbers for each exit of each Sierra statement, from the CASM code
//! of the contract. The compiled contract then adds constants and reports the VM values.
//!
//! ## Steps
//!
//! One step is one executed CASM instruction. The step count of a statement exit is the number of
//! instructions on the path from the start of the statement to that exit.
//!
//! ## Memory holes
//!
//! A memory hole is a cell that `ap` passed and that no instruction operand addressed. The VM marks
//! the `dst`, `op0` and `op1` addresses of each instruction as accessed. A write from a hint does
//! not mark the cell.
//!
//! The analysis follows each function and tracks the cells that are passed and not accessed. It
//! adds one hole when `ap` passes a cell that is not accessed. It removes one hole when an
//! instruction accesses such a cell.
//!
//! ## Syscall responses
//!
//! The results of a syscall are references to cells of the syscall segment. A result cell is
//! accessed only when a later statement stores the result. A result that the contract drops
//! leaves holes. The syscall result analysis follows the result variables of each function. It adds the
//! result cells as holes at the syscall and removes them at the first store.
//!
//! ## Costs that the runtime counts
//!
//! The helper code of `felt252_dict_squash` has loops, so its cost depends on the dictionary. The
//! analysis does not enter that code. The runtime computes its cost at each squash.
//!
//! ## Soundness
//!
//! The table holds a cost only when the cost is the same for every execution. If the state of a
//! cell differs between two paths and an instruction accesses that cell, the builder returns
//! [`VmResourcesError::PathDependentCell`]. The caller must then run the contract in the VM.

use self::{response::ResponseAnalysis, stack::StackAnalysis};
use cairo_lang_sierra::program::Program;
use cairo_lang_starknet_classes::{
    casm_contract_class::CasmContractClass, contract_class::ContractClass,
};
use num_bigint::BigUint;

mod response;
mod stack;

/// Reason why a contract has no VM resource table.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VmResourcesError {
    #[error("the CASM instruction at offset {0} is not supported")]
    UnsupportedInstruction(usize),
    #[error("the memory holes at offset {0} depend on the execution path")]
    PathDependentCell(usize),
    #[error("the instruction at offset {0} belongs to two functions")]
    SharedCode(usize),
    #[error("the function at offset {0} is too large to analyse")]
    FunctionTooLarge(usize),
    #[error("statement {0} calls helper code with a cost that is not fixed")]
    UnsupportedHelper(usize),
    #[error("statement {0} uses a syscall result in a way that is not supported")]
    UnsupportedResponseUse(usize),
    #[error("the syscall result that statement {0} stores depends on the execution path")]
    PathDependentResponse(usize),
    #[error("the program registry is not valid: {0}")]
    Registry(String),
    #[error("the cost of statement {0} depends on its operands and no rule selects the cost")]
    VariableCost(usize),
    #[error("the statement offsets do not match the program")]
    MalformedInput,
    /// The compiled CASM bytecode is not the bytecode that the VM executes.
    #[error("the compiled CASM bytecode is not equal to the executed CASM bytecode")]
    BytecodeMismatch,
}

/// Cost of one path through a statement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cost {
    /// Number of executed CASM instructions.
    pub steps: u64,
    /// Change of the memory hole count. A statement can fill holes that an earlier one made.
    pub holes: i64,
}

/// Costs of every statement exit of a program.
///
/// ## Layout
///
/// `exits[statement][branch]` holds the possible costs of that exit, in ascending order. A return
/// statement has one exit. One cost means that the cost is fixed. More than one cost means that
/// the path inside the statement depends on the operand values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmResourceTable {
    pub exits: Vec<Vec<Vec<Cost>>>,
}

impl VmResourceTable {
    /// Build the table of a program.
    ///
    /// ## Arguments
    ///
    /// - `program`: the Sierra program of the contract.
    /// - `bytecode`: the CASM code that the VM executes for this program.
    /// - `statement_offsets`: the start and end offset in `bytecode` of each Sierra statement.
    ///
    /// The table is valid only for this exact `bytecode`. Take it from the same compilation that
    /// produces the CASM class of the contract.
    pub fn build(
        program: &Program,
        bytecode: &[BigUint],
        statement_offsets: &[(usize, usize)],
    ) -> Result<Self, VmResourcesError> {
        let mut exits = StackAnalysis::run(program, bytecode, statement_offsets)?.exit_costs()?;
        let response_holes = ResponseAnalysis::new(program)?.run()?;
        for (branches, branch_holes) in exits.iter_mut().zip(&response_holes) {
            for (costs, holes) in branches.iter_mut().zip(branch_holes) {
                costs.iter_mut().for_each(|cost| cost.holes += holes);
            }
        }
        Ok(Self { exits })
    }

    /// Build the table of a contract class. The function compiles the class to CASM.
    ///
    /// The result is valid only when the VM executes the CASM of the same compiler version. Use
    /// [`from_contract_class_for_casm`](Self::from_contract_class_for_casm) when the CASM class
    /// that the VM executes is available.
    pub fn from_contract_class(class: &ContractClass) -> Result<Self, VmResourcesError> {
        Self::from_compilation(class, None)
    }

    /// Build the table of a contract class for the CASM class `executed` that the VM executes.
    ///
    /// The function compiles the class to CASM. If the bytecode is not equal to the bytecode of
    /// `executed`, the costs do not apply and the function returns
    /// [`VmResourcesError::BytecodeMismatch`]. A CASM class from another compiler version is an
    /// example.
    pub fn from_contract_class_for_casm(
        class: &ContractClass,
        executed: &CasmContractClass,
    ) -> Result<Self, VmResourcesError> {
        Self::from_compilation(class, Some(executed))
    }

    /// Compile `class` to CASM and build the table. With `executed`, require equal bytecode.
    fn from_compilation(
        class: &ContractClass,
        executed: Option<&CasmContractClass>,
    ) -> Result<Self, VmResourcesError> {
        let invalid = |error: &dyn std::fmt::Display| VmResourcesError::Registry(error.to_string());
        let extracted = class
            .extract_sierra_program(false)
            .map_err(|e| invalid(&e))?;
        let program = extracted.program.clone();
        let (casm, debug_info) = CasmContractClass::from_contract_class_with_debug_info(
            class.clone(),
            extracted,
            false,
            usize::MAX,
        )
        .map_err(|e| invalid(&e))?;
        if executed.is_some_and(|executed| executed.bytecode != casm.bytecode) {
            return Err(VmResourcesError::BytecodeMismatch);
        }
        let bytecode: Vec<BigUint> = casm.bytecode.into_iter().map(|word| word.value).collect();
        let offsets: Vec<(usize, usize)> = debug_info
            .sierra_statement_info
            .iter()
            .map(|info| (info.start_offset, info.end_offset))
            .collect();
        Self::build(&program, &bytecode, &offsets)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        stack::{MAX_OPCODE_EXTENSION, OPCODE_EXTENSION_SHIFT, RET_INSTRUCTION},
        *,
    };
    use cairo_lang_sierra::ProgramParser;

    /// `ap += 3`.
    const AP_ADD_3: [u64; 2] = [0x0407_8001_7fff_7fff, 3];
    /// `[ap] = 5, ap++`.
    const WRITE_AND_ADVANCE: [u64; 2] = [0x4806_8001_7fff_8000, 5];
    /// `[ap - 1] = 7`.
    const WRITE_BELOW_AP: [u64; 2] = [0x4006_8001_7fff_7fff, 7];
    /// `[fp - 1] = [fp - 1] + 1`.
    const FAIL: [u64; 2] = [0x4027_8001_7fff_7fff, 1];

    /// A program with three statements. The analysis reads only its shape.
    fn program() -> Program {
        ProgramParser::new()
            .parse(
                "type felt252 = felt252;
                libfunc felt252_const<1> = felt252_const<1>;
                libfunc store_temp<felt252> = store_temp<felt252>;
                felt252_const<1>() -> ([0]);
                store_temp<felt252>([0]) -> ([0]);
                return([0]);
                test@0() -> (felt252);",
            )
            .expect("the test program is valid")
    }

    fn words(parts: &[&[u64]]) -> Vec<BigUint> {
        parts
            .iter()
            .flat_map(|part| part.iter().map(|word| BigUint::from(*word)))
            .collect()
    }

    fn fixed(table: &VmResourceTable, statement: usize) -> Cost {
        let costs = &table.exits[statement][0];
        assert_eq!(costs.len(), 1, "statement {statement} has costs {costs:?}");
        costs[0]
    }

    #[test]
    fn skipped_cells_are_holes() {
        let bytecode = words(&[&AP_ADD_3, &WRITE_AND_ADVANCE, &[RET_INSTRUCTION]]);
        let table = VmResourceTable::build(&program(), &bytecode, &[(0, 2), (2, 4), (4, 5)])
            .expect("the code is supported");
        assert_eq!(fixed(&table, 0), Cost { steps: 1, holes: 3 });
        assert_eq!(fixed(&table, 1), Cost { steps: 1, holes: 0 });
        assert_eq!(fixed(&table, 2), Cost { steps: 1, holes: 0 });
    }

    #[test]
    fn late_access_fills_a_hole() {
        let bytecode = words(&[&AP_ADD_3, &WRITE_BELOW_AP, &[RET_INSTRUCTION]]);
        let table = VmResourceTable::build(&program(), &bytecode, &[(0, 2), (2, 4), (4, 5)])
            .expect("the code is supported");
        assert_eq!(fixed(&table, 0), Cost { steps: 1, holes: 3 });
        assert_eq!(
            fixed(&table, 1),
            Cost {
                steps: 1,
                holes: -1
            }
        );
    }

    #[test]
    fn code_after_a_failure_is_not_reached() {
        let bytecode = words(&[&AP_ADD_3, &FAIL, &[RET_INSTRUCTION]]);
        let table = VmResourceTable::build(&program(), &bytecode, &[(0, 2), (2, 4), (4, 5)])
            .expect("the code is supported");
        assert!(
            table.exits[1][0].is_empty(),
            "the failure has no exit: {:?}",
            table.exits[1]
        );
        assert!(
            table.exits[2][0].is_empty(),
            "the return is not reached: {:?}",
            table.exits[2]
        );
    }

    #[test]
    fn wrong_offsets_are_rejected() {
        let bytecode = words(&[&[RET_INSTRUCTION]]);
        assert_eq!(
            VmResourceTable::build(&program(), &bytecode, &[(0, 1)]),
            Err(VmResourcesError::MalformedInput)
        );
        assert_eq!(
            VmResourceTable::build(&program(), &bytecode, &[(0, 0), (0, 0), (0, 9)]),
            Err(VmResourcesError::MalformedInput)
        );
    }

    #[test]
    fn unknown_opcode_extensions_are_rejected() {
        let bytecode = vec![
            BigUint::from((MAX_OPCODE_EXTENSION + 1) << OPCODE_EXTENSION_SHIFT),
            BigUint::from(RET_INSTRUCTION),
        ];
        assert_eq!(
            VmResourceTable::build(&program(), &bytecode, &[(0, 0), (0, 1), (1, 2)]),
            Err(VmResourcesError::UnsupportedInstruction(0))
        );
    }
}
