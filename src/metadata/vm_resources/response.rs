//! # Syscall result analysis
//!
//! Follow the results of each syscall through the Sierra variables and compute the memory holes
//! that the results leave in the syscall segment.

use super::VmResourcesError;
use cairo_lang_sierra::{
    extensions::{
        core::{CoreLibfunc, CoreType},
        ConcreteLibfunc,
    },
    program::{BranchTarget, Program, Statement},
    program_registry::ProgramRegistry,
};
use cairo_lang_sierra_type_size::get_type_size_map;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Suffix of the name of every syscall libfunc.
const SYSCALL_SUFFIX: &str = "_syscall";
/// Name of the type of the syscall pointer. The pointer is a computed value, not a result cell.
const SYSTEM_TYPE: &str = "System";

/// One cell of one syscall result: (statement, branch, result index, cell index).
type ResponseCell = (usize, usize, usize, i64);

/// Cells of a variable. `None` is a cell that is not a syscall result cell.
type VariableCells = Vec<Option<ResponseCell>>;

/// State of the syscall results before one statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ResponseState {
    /// Result cells that each variable refers to. A variable with no result cell is absent.
    variables: BTreeMap<u64, VariableCells>,
    /// Result cells that no statement stored on any path.
    unread: BTreeSet<ResponseCell>,
    /// Result cells that a statement stored on some paths only.
    differs: BTreeSet<ResponseCell>,
}

impl ResponseState {
    fn join(&self, other: &ResponseState) -> ResponseState {
        let mut differs: BTreeSet<ResponseCell> =
            self.differs.union(&other.differs).copied().collect();
        differs.extend(self.unread.symmetric_difference(&other.unread));
        let mut variables = BTreeMap::new();
        for (variable, cells) in &self.variables {
            match other.variables.get(variable) {
                Some(other_cells) if other_cells == cells => {
                    variables.insert(*variable, cells.clone());
                }
                // The variable refers to different cells on the two paths.
                Some(other_cells) => differs.extend(cells.iter().chain(other_cells).flatten()),
                None => {}
            }
        }
        ResponseState {
            variables,
            unread: self.unread.intersection(&other.unread).copied().collect(),
            differs,
        }
    }
}

/// How a libfunc treats an argument that refers to a syscall result.
enum ResponseUse {
    /// The libfunc reads the cells of the result.
    Store,
    /// The libfunc forgets the argument.
    Drop,
    /// Each output refers to the cells of the argument. No cell is read.
    Copy,
    /// The output holds the cells of the arguments in order. No cell is read. The vector holds
    /// the cell count of each argument.
    Construct(Vec<i64>),
    /// The outputs split the cells of the argument. No cell is read. The vector holds the cell
    /// count of each output.
    Deconstruct(Vec<i64>),
    /// The libfunc is a syscall. Its outputs are new results. The vector holds the cell count of
    /// each output of each branch. `None` is an output that is not a result.
    Syscall(Vec<Vec<Option<i64>>>),
    /// The libfunc does not accept a reference to a result that is not stored.
    Other,
}

/// Analysis of the holes that syscall results leave in the syscall segment.
pub(super) struct ResponseAnalysis<'a> {
    program: &'a Program,
    uses: Vec<ResponseUse>,
    has_syscall: bool,
}

impl<'a> ResponseAnalysis<'a> {
    pub(super) fn new(program: &'a Program) -> Result<Self, VmResourcesError> {
        let registry = ProgramRegistry::<CoreType, CoreLibfunc>::new(program)
            .map_err(|error| VmResourcesError::Registry(error.to_string()))?;
        let type_sizes = get_type_size_map(program, &registry)
            .map_err(|error| VmResourcesError::Registry(error.to_string()))?;
        let libfunc_names: HashMap<_, _> = program
            .libfunc_declarations
            .iter()
            .map(|declaration| (&declaration.id, declaration.long_id.generic_id.0.as_str()))
            .collect();
        let system_types: HashSet<_> = program
            .type_declarations
            .iter()
            .filter(|declaration| declaration.long_id.generic_id.0 == SYSTEM_TYPE)
            .map(|declaration| &declaration.id)
            .collect();
        let size = |ty| {
            type_sizes
                .get(ty)
                .map(|cells| i64::from(*cells))
                .ok_or(VmResourcesError::MalformedInput)
        };

        let mut uses = Vec::with_capacity(program.statements.len());
        let mut has_syscall = false;
        for statement in &program.statements {
            let Statement::Invocation(invocation) = statement else {
                uses.push(ResponseUse::Other);
                continue;
            };
            let name = *libfunc_names
                .get(&invocation.libfunc_id)
                .ok_or(VmResourcesError::MalformedInput)?;
            let libfunc = || {
                registry
                    .get_libfunc(&invocation.libfunc_id)
                    .map_err(|error| VmResourcesError::Registry(error.to_string()))
            };
            uses.push(match name {
                "store_temp" | "store_local" => ResponseUse::Store,
                "drop" => ResponseUse::Drop,
                "dup" | "rename" | "snapshot_take" | "enum_init" => ResponseUse::Copy,
                // The compiler emits no code for these casts. The result is the same cell.
                "class_hash_to_felt252"
                | "contract_address_to_felt252"
                | "storage_address_to_felt252" => ResponseUse::Copy,
                "struct_construct" => ResponseUse::Construct(
                    libfunc()?
                        .param_signatures()
                        .iter()
                        .map(|param| size(&param.ty))
                        .collect::<Result<_, _>>()?,
                ),
                "struct_deconstruct" | "struct_snapshot_deconstruct" => ResponseUse::Deconstruct(
                    libfunc()?
                        .branch_signatures()
                        .first()
                        .ok_or(VmResourcesError::MalformedInput)?
                        .vars
                        .iter()
                        .map(|variable| size(&variable.ty))
                        .collect::<Result<_, _>>()?,
                ),
                name if name.ends_with(SYSCALL_SUFFIX) => {
                    has_syscall = true;
                    ResponseUse::Syscall(
                        libfunc()?
                            .branch_signatures()
                            .iter()
                            .map(|signature| {
                                signature
                                    .vars
                                    .iter()
                                    .map(|variable| {
                                        if system_types.contains(&variable.ty) {
                                            Ok(None)
                                        } else {
                                            size(&variable.ty).map(Some)
                                        }
                                    })
                                    .collect::<Result<_, _>>()
                            })
                            .collect::<Result<_, _>>()?,
                    )
                }
                _ => ResponseUse::Other,
            });
        }
        Ok(Self {
            program,
            uses,
            has_syscall,
        })
    }

    /// Apply branch `branch` of statement `index` to `state`. Return the new state and the hole
    /// change.
    fn apply(
        &self,
        index: usize,
        branch: usize,
        mut state: ResponseState,
    ) -> Result<(ResponseState, i64), VmResourcesError> {
        let Statement::Invocation(invocation) = &self.program.statements[index] else {
            return Ok((state, 0));
        };
        let results = &invocation.branches[branch].results;
        let mut holes = 0;
        let arguments: Vec<Option<VariableCells>> = invocation
            .args
            .iter()
            .map(|argument| state.variables.remove(&argument.id))
            .collect();
        let set = |state: &mut ResponseState, variable: u64, cells: VariableCells| {
            if cells.iter().any(Option::is_some) {
                state.variables.insert(variable, cells);
            }
        };
        match &self.uses[index] {
            ResponseUse::Drop => {}
            ResponseUse::Copy => {
                if let Some(cells) = arguments.into_iter().flatten().next() {
                    for result in results {
                        set(&mut state, result.id, cells.clone());
                    }
                }
            }
            ResponseUse::Construct(sizes) => {
                let cells = arguments
                    .into_iter()
                    .zip(sizes)
                    .flat_map(|(cells, size)| cells.unwrap_or_else(|| vec![None; *size as usize]))
                    .collect();
                if let Some(result) = results.first() {
                    set(&mut state, result.id, cells);
                }
            }
            ResponseUse::Deconstruct(sizes) => {
                if let Some(cells) = arguments.into_iter().flatten().next() {
                    let mut rest = cells.as_slice();
                    for (result, size) in results.iter().zip(sizes) {
                        let (head, tail) = rest
                            .split_at_checked(*size as usize)
                            .ok_or(VmResourcesError::UnsupportedResponseUse(index))?;
                        set(&mut state, result.id, head.to_vec());
                        rest = tail;
                    }
                }
            }
            ResponseUse::Store => {
                for cell in arguments.iter().flatten().flatten().flatten() {
                    if state.differs.contains(cell) {
                        return Err(VmResourcesError::PathDependentResponse(index));
                    }
                    if state.unread.remove(cell) {
                        holes -= 1;
                    }
                }
            }
            ResponseUse::Syscall(_) | ResponseUse::Other => {
                // These libfuncs take stored values only. The compiler stores a result before it
                // passes the result to them.
                if arguments
                    .iter()
                    .flatten()
                    .flatten()
                    .flatten()
                    .any(|cell| state.unread.contains(cell) || state.differs.contains(cell))
                {
                    return Err(VmResourcesError::UnsupportedResponseUse(index));
                }
                if let ResponseUse::Syscall(sizes) = &self.uses[index] {
                    for (result, (variable, size)) in results.iter().zip(&sizes[branch]).enumerate()
                    {
                        let Some(size) = size else { continue };
                        let cells: Vec<ResponseCell> = (0..*size)
                            .map(|cell| (index, branch, result, cell))
                            .collect();
                        holes += size;
                        state.unread.extend(&cells);
                        set(
                            &mut state,
                            variable.id,
                            cells.into_iter().map(Some).collect(),
                        );
                    }
                }
            }
        }
        Ok((state, holes))
    }

    /// Compute the hole change of each branch of each statement.
    pub(super) fn run(&self) -> Result<Vec<Vec<i64>>, VmResourcesError> {
        let statements = &self.program.statements;
        let mut changes: Vec<Vec<i64>> = statements
            .iter()
            .map(|statement| match statement {
                Statement::Invocation(invocation) => vec![0; invocation.branches.len()],
                Statement::Return(_) => vec![0],
            })
            .collect();
        // A program with no syscall has no result cell.
        if !self.has_syscall {
            return Ok(changes);
        }
        for function in &self.program.funcs {
            let entry = function.entry_point.0;
            let mut states: HashMap<usize, ResponseState> =
                HashMap::from([(entry, ResponseState::default())]);
            let mut work: BTreeSet<usize> = BTreeSet::from([entry]);
            while let Some(index) = work.pop_first() {
                let Some(Statement::Invocation(invocation)) = statements.get(index) else {
                    continue;
                };
                for (branch, info) in invocation.branches.iter().enumerate() {
                    let (state, holes) = self.apply(index, branch, states[&index].clone())?;
                    changes[index][branch] = holes;
                    let target = match &info.target {
                        BranchTarget::Fallthrough => index + 1,
                        BranchTarget::Statement(target) => target.0,
                    };
                    let joined = match states.get(&target) {
                        Some(old) => state.join(old),
                        None => state,
                    };
                    if states.get(&target) != Some(&joined) {
                        states.insert(target, joined);
                        work.insert(target);
                    }
                }
            }
        }
        Ok(changes)
    }
}
