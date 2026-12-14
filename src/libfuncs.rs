//! # Compiler libfunc infrastructure
//!
//! Contains libfunc generation stuff (aka. the actual instructions).

use crate::{
    error::{panic::ToNativeAssertError, Error as CoreLibfuncBuilderError, Result},
    metadata::{
        runtime_bindings::RuntimeBindingsMeta,
        vm_resources::{Cost, VmResourcesError},
        MetadataStorage,
    },
    native_panic,
    types::TypeBuilder,
    utils::ProgramRegistryExt,
};
use bumpalo::Bump;
use cairo_lang_sierra::{
    extensions::{
        core::{CoreConcreteLibfunc, CoreLibfunc, CoreType, CoreTypeConcrete},
        int::{
            signed::{Sint16Traits, Sint32Traits, Sint64Traits, Sint8Traits},
            unsigned::{Uint16Traits, Uint32Traits, Uint64Traits, Uint8Traits},
        },
        lib_func::{BranchSignature, ParamSignature},
        starknet::StarknetTypeConcrete,
        ConcreteLibfunc,
    },
    ids::FunctionId,
    program_registry::ProgramRegistry,
};
use itertools::Itertools;
use melior::{
    dialect::{
        arith::{self, CmpiPredicate},
        cf, llvm, ods,
    },
    helpers::{ArithBlockExt, BuiltinBlockExt, LlvmBlockExt},
    ir::{
        attribute::{FlatSymbolRefAttribute, StringAttribute, TypeAttribute},
        operation::OperationBuilder,
        r#type::IntegerType,
        Attribute, Block, BlockLike, BlockRef, Location, Module, Region, Value, ValueLike,
    },
    Context,
};
use num_bigint::BigInt;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    error::Error,
    ops::Deref,
    sync::atomic::{AtomicBool, Ordering},
};

mod array;
mod blake;
mod r#bool;
mod bounded_int;
mod r#box;
mod bytes31;
mod cast;
mod circuit;
mod r#const;
mod coupon;
mod debug;
mod drop;
mod dup;
mod ec;
mod r#enum;
mod felt252;
mod felt252_dict;
mod felt252_dict_entry;
mod function_call;
mod gas;
mod gas_reserve;
mod int;
mod int_range;
mod mem;
mod nullable;
mod pedersen;
mod poseidon;
mod qm31;
mod squashed_dict;
mod starknet;
mod r#struct;
mod uint256;
mod uint512;

/// Generation of MLIR operations from their Sierra counterparts.
///
/// All possible Sierra libfuncs must implement it. It is already implemented for all the core
/// libfuncs, contained in [CoreConcreteLibfunc].
pub trait LibfuncBuilder {
    /// Error type returned by this trait's methods.
    type Error: Error;

    /// Generate the MLIR operations.
    fn build<'ctx, 'this>(
        &self,
        context: &'ctx Context,
        registry: &ProgramRegistry<CoreType, CoreLibfunc>,
        entry: &'this Block<'ctx>,
        location: Location<'ctx>,
        helper: &LibfuncHelper<'ctx, 'this>,
        metadata: &mut MetadataStorage,
    ) -> Result<()>;

    /// Return the target function if the statement is a function call.
    ///
    /// This is used by the compiler to check whether a statement is a function call and apply the
    /// tail recursion logic.
    fn is_function_call(&self) -> Option<&FunctionId>;
}

impl LibfuncBuilder for CoreConcreteLibfunc {
    type Error = CoreLibfuncBuilderError;

    fn build<'ctx, 'this>(
        &self,
        context: &'ctx Context,
        registry: &ProgramRegistry<CoreType, CoreLibfunc>,
        entry: &'this Block<'ctx>,
        location: Location<'ctx>,
        helper: &LibfuncHelper<'ctx, 'this>,
        metadata: &mut MetadataStorage,
    ) -> Result<()> {
        match self {
            Self::ApTracking(_) | Self::BranchAlign(_) | Self::UnconditionalJump(_) => {
                build_noop::<0, false>(
                    context,
                    registry,
                    entry,
                    location,
                    helper,
                    metadata,
                    self.param_signatures(),
                )
            }
            Self::Array(selector) => self::array::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Bool(selector) => self::r#bool::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::BoundedInt(info) => {
                self::bounded_int::build(context, registry, entry, location, helper, metadata, info)
            }
            Self::Box(selector) => self::r#box::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Bytes31(selector) => self::bytes31::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Cast(selector) => self::cast::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Circuit(info) => {
                self::circuit::build(context, registry, entry, location, helper, metadata, info)
            }
            Self::Const(selector) => self::r#const::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Coupon(selector) => self::coupon::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::CouponCall(info) => self::function_call::build(
                context, registry, entry, location, helper, metadata, info,
            ),
            Self::Debug(selector) => self::debug::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Trace(_) => native_panic!("Implement trace libfunc"),
            Self::Drop(info) => {
                self::drop::build(context, registry, entry, location, helper, metadata, info)
            }
            Self::Dup(info) | Self::SnapshotTake(info) => {
                self::dup::build(context, registry, entry, location, helper, metadata, info)
            }
            Self::Ec(selector) => self::ec::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Enum(selector) => self::r#enum::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Felt252(selector) => self::felt252::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Felt252Dict(selector) => self::felt252_dict::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Felt252SquashedDict(selector) => self::squashed_dict::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Felt252DictEntry(selector) => self::felt252_dict_entry::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::FunctionCall(info) => self::function_call::build(
                context, registry, entry, location, helper, metadata, info,
            ),
            Self::Gas(selector) => self::gas::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::IntRange(selector) => self::int_range::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Blake(selector) => self::blake::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Mem(selector) => self::mem::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Nullable(selector) => self::nullable::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Pedersen(selector) => self::pedersen::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Poseidon(selector) => self::poseidon::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Sint8(selector) => self::int::build_signed::<Sint8Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Sint16(selector) => self::int::build_signed::<Sint16Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Sint32(selector) => self::int::build_signed::<Sint32Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Sint64(selector) => self::int::build_signed::<Sint64Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Sint128(selector) => self::int::build_i128(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Starknet(selector) => self::starknet::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Struct(selector) => self::r#struct::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint8(selector) => self::int::build_unsigned::<Uint8Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint16(selector) => self::int::build_unsigned::<Uint16Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint32(selector) => self::int::build_unsigned::<Uint32Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint64(selector) => self::int::build_unsigned::<Uint64Traits>(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint128(selector) => self::int::build_u128(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint256(selector) => self::uint256::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::Uint512(selector) => self::uint512::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::UnwrapNonZero(info) => build_noop::<1, false>(
                context,
                registry,
                entry,
                location,
                helper,
                metadata,
                &info.signature.param_signatures,
            ),
            Self::QM31(selector) => self::qm31::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::GasReserve(selector) => self::gas_reserve::build(
                context, registry, entry, location, helper, metadata, selector,
            ),
            Self::UnsafePanic(_) => native_panic!("Implement unsafe_panic libfunc"),
            Self::DummyFunctionCall(_) => native_panic!("Implement dummy_function_call libfunc"),
        }
    }

    fn is_function_call(&self) -> Option<&FunctionId> {
        match self {
            CoreConcreteLibfunc::FunctionCall(info) => Some(&info.function.id),
            CoreConcreteLibfunc::CouponCall(info) => Some(&info.function.id),
            _ => None,
        }
    }
}

/// Helper struct which contains logic generation for extra MLIR blocks and branch operations to the
/// next statements.
///
/// Each branch index should be present in exactly one call a branching method (either
/// [`br`](#method.br) or [`cond_br`](#method.cond_br)).
///
/// This helper is necessary because the statement following the current one may not have the same
/// arguments as the results returned by the current statement. Because of that, a direct jump
/// cannot be made and some processing is required.
/// Bit width of the two arguments of `cairo_native__vm_resources_add`.
pub const VM_COST_BITS: u32 = 64;

/// VM resource cost of one statement, and the means to add it at run time.
pub struct VmCostEmitter<'ctx, 'this> {
    /// MLIR context of the module.
    pub context: &'ctx Context,
    /// Possible costs of each exit of the statement, in ascending order.
    pub exits: Vec<Vec<Cost>>,
    /// Index of the statement, for error reports.
    pub statement: usize,
    /// Position of the cost that each exit takes. Only for an exit with more than one cost.
    pub indexes: RefCell<HashMap<usize, Value<'ctx, 'this>>>,
}

pub struct LibfuncHelper<'ctx, 'this>
where
    'this: 'ctx,
{
    pub module: &'this Module<'ctx>,
    pub init_block: &'this BlockRef<'ctx, 'this>,
    /// The pointer to the builtin costs table, if the current function already fetched it.
    pub builtin_costs_ptr: &'this Cell<Option<Value<'ctx, 'this>>>,

    pub region: &'this Region<'ctx>,
    pub blocks_arena: &'this Bump,
    pub last_block: Cell<&'this BlockRef<'ctx, 'this>>,

    pub branches: Vec<(&'this Block<'ctx>, Vec<BranchArg<'ctx, 'this>>)>,
    pub results: Vec<Vec<Cell<Option<Value<'ctx, 'this>>>>>,

    /// Emitter of the VM resource cost of the statement. `None` when the contract has no VM
    /// resource table or when every exit of the statement has no cost.
    pub vm_costs: Option<VmCostEmitter<'ctx, 'this>>,

    #[cfg(feature = "with-libfunc-profiling")]
    // Since function calls don't get profiled, this field is optional
    pub profiler: Option<(
        crate::metadata::profiler::ProfilerMeta,
        cairo_lang_sierra::program::StatementIdx,
        (Value<'ctx, 'this>, Value<'ctx, 'this>),
    )>,
}

impl<'ctx, 'this> LibfuncHelper<'ctx, 'this>
where
    'this: 'ctx,
{
    #[doc(hidden)]
    pub(crate) fn results(self) -> Result<Vec<Vec<Value<'ctx, 'this>>>> {
        self.results
            .into_iter()
            .enumerate()
            .map(|(branch_idx, x)| {
                x.into_iter()
                    .enumerate()
                    .map(|(arg_idx, x)| {
                        x.into_inner().to_native_assert_error(&format!(
                            "Argument #{arg_idx} of branch {branch_idx} doesn't have a value."
                        ))
                    })
                    .collect()
            })
            .collect()
    }

    /// Return the pointer to the builtin costs table.
    ///
    /// ## Caching
    ///
    /// The first request emits the runtime call in the init block. The init block dominates the
    /// whole function, so the next requests reuse the same value. The runtime call returns the
    /// address of a thread local, which is constant for the duration of the function. LLVM
    /// cannot merge the calls by itself, because the call is indirect.
    pub fn builtin_costs_ptr(
        &self,
        context: &'ctx Context,
        metadata: &mut MetadataStorage,
        location: Location<'ctx>,
    ) -> Result<Value<'ctx, 'this>> {
        if let Some(value) = self.builtin_costs_ptr.get() {
            return Ok(value);
        }

        let value = metadata
            .get_mut::<crate::metadata::runtime_bindings::RuntimeBindingsMeta>()
            .ok_or(crate::error::Error::MissingMetadata)?
            .get_costs_builtin(context, self.module, self.init_block, location)?
            .result(0)?
            .into();
        self.builtin_costs_ptr.set(Some(value));

        Ok(value)
    }

    /// Divide two unsigned integers that are wider than 128 bits.
    ///
    /// Returns the quotient and the remainder. Both operands must have the type `ty`, which is an
    /// integer of `bits` bits. The division runs in the runtime, because LLVM expands a wide
    /// division into one loop iteration per bit.
    #[allow(clippy::too_many_arguments)]
    pub fn wide_div_rem(
        &self,
        context: &'ctx Context,
        metadata: &mut MetadataStorage,
        block: &'this Block<'ctx>,
        location: Location<'ctx>,
        [lhs, rhs]: [Value<'ctx, 'this>; 2],
        ty: melior::ir::Type<'ctx>,
        bits: u32,
    ) -> Result<(Value<'ctx, 'this>, Value<'ctx, 'this>)> {
        let layout = crate::utils::get_integer_layout(bits);
        let init_block = self.init_block();
        let quotient_ptr = init_block.alloca1(context, location, ty, layout.align())?;
        let remainder_ptr = init_block.alloca1(context, location, ty, layout.align())?;
        let lhs_ptr = init_block.alloca1(context, location, ty, layout.align())?;
        let rhs_ptr = init_block.alloca1(context, location, ty, layout.align())?;

        block.store(context, location, lhs_ptr, lhs)?;
        block.store(context, location, rhs_ptr, rhs)?;

        let len = block.const_int(context, location, bits / 8, 64)?;
        metadata
            .get_or_insert_with(crate::metadata::runtime_bindings::RuntimeBindingsMeta::default)
            .uint_div_rem(
                context,
                self.module,
                block,
                [quotient_ptr, remainder_ptr, lhs_ptr, rhs_ptr],
                len,
                location,
            )?;

        Ok((
            block.load(context, location, quotient_ptr, ty)?,
            block.load(context, location, remainder_ptr, ty)?,
        ))
    }

    /// Return the initialization block.
    ///
    /// The init block is used for `llvm.alloca` instructions. It is guaranteed to not be executed
    /// multiple times on tail-recursive functions. This property allows generating tail-recursive
    /// functions that do not grow the stack.
    pub fn init_block(&self) -> &'this Block<'ctx> {
        self.init_block
    }

    /// Inserts a new block after all the current libfunc's blocks.
    pub fn append_block(&self, block: Block<'ctx>) -> &'this Block<'ctx> {
        let block = self
            .region
            .insert_block_after(*self.last_block.get(), block);

        let block_ref: &'this mut BlockRef<'ctx, 'this> = self.blocks_arena.alloc(block);
        self.last_block.set(block_ref);

        block_ref
    }

    /// Creates an unconditional branching operation out of the libfunc and into the next statement.
    ///
    /// This method will also store the returned values so that they can be moved into the state and
    /// used later on when required.
    fn br(
        &self,
        block: &'this Block<'ctx>,
        branch: usize,
        results: &[Value<'ctx, 'this>],
        location: Location<'ctx>,
    ) -> Result<()> {
        let (successor, operands) = &self.branches[branch];

        for (dst, src) in self.results[branch].iter().zip(results) {
            dst.replace(Some(*src));
        }

        let destination_operands = operands
            .iter()
            .copied()
            .map(|op| match op {
                BranchArg::External(x) => x,
                BranchArg::Returned(i) => results[i],
            })
            .collect::<Vec<_>>();

        #[cfg(feature = "with-libfunc-profiling")]
        self.push_profiler_frame(
            unsafe { self.context().to_ref() },
            self.module,
            block,
            location,
        )?;

        if let Some(cost) = self.vm_cost(block, branch, location)? {
            self.emit_vm_cost(block, cost, location)?;
        }

        block.append_operation(cf::br(successor, &destination_operands, location));
        Ok(())
    }

    /// Creates a conditional binary branching operation, potentially jumping out of the libfunc and
    /// into the next statement.
    ///
    /// While generating a `cond_br` that doesn't jump out of the libfunc is possible, it should be
    /// avoided whenever possible. In those cases just use [melior::dialect::cf::cond_br].
    ///
    /// This method will also store the returned values so that they can be moved into the state and
    /// used later on when required.
    // TODO: Allow one block to be libfunc-internal.
    fn cond_br(
        &self,
        context: &'ctx Context,
        block: &'this Block<'ctx>,
        condition: Value<'ctx, 'this>,
        branches: [usize; 2],
        results: [&[Value<'ctx, 'this>]; 2],
        location: Location<'ctx>,
    ) -> Result<()> {
        let (block_true, args_true) = {
            let (successor, operands) = &self.branches[branches[0]];

            for (dst, src) in self.results[branches[0]].iter().zip(results[0]) {
                dst.replace(Some(*src));
            }

            let destination_operands = operands
                .iter()
                .copied()
                .map(|op| match op {
                    BranchArg::External(x) => x,
                    BranchArg::Returned(i) => results[0][i],
                })
                .collect::<Vec<_>>();

            (*successor, destination_operands)
        };

        let (block_false, args_false) = {
            let (successor, operands) = &self.branches[branches[1]];

            for (dst, src) in self.results[branches[1]].iter().zip(results[1]) {
                dst.replace(Some(*src));
            }

            let destination_operands = operands
                .iter()
                .copied()
                .map(|op| match op {
                    BranchArg::External(x) => x,
                    BranchArg::Returned(i) => results[1][i],
                })
                .collect::<Vec<_>>();

            (*successor, destination_operands)
        };

        #[cfg(feature = "with-libfunc-profiling")]
        self.push_profiler_frame(context, self.module, block, location)?;

        let costs = [
            self.vm_cost(block, branches[0], location)?,
            self.vm_cost(block, branches[1], location)?,
        ];
        if costs.iter().any(Option::is_some) {
            let zero = block.const_int(context, location, 0, VM_COST_BITS)?;
            let [cost_true, cost_false] = costs.map(|cost| cost.unwrap_or([zero, zero]));
            let mut cost = [zero, zero];
            for (cost, (if_true, if_false)) in
                cost.iter_mut().zip(cost_true.into_iter().zip(cost_false))
            {
                *cost = block
                    .append_op_result(arith::select(condition, if_true, if_false, location))?;
            }
            self.emit_vm_cost(block, cost, location)?;
        }

        block.append_operation(cf::cond_br(
            context,
            condition,
            block_true,
            block_false,
            &args_true,
            &args_false,
            location,
        ));
        Ok(())
    }

    /// Return the possible costs of exit `branch` when the libfunc must select one of them.
    ///
    /// The libfunc then calls [`set_vm_cost_index`](Self::set_vm_cost_index) before it branches.
    pub fn vm_cost_choices(&self, branch: usize) -> Option<&[Cost]> {
        let costs = self.vm_costs.as_ref()?.exits.get(branch)?;
        (costs.len() > 1).then_some(costs.as_slice())
    }

    /// Select the cost of exit `branch`. `index` is a 64-bit integer: the position of the cost in
    /// the ascending list that [`vm_cost_choices`](Self::vm_cost_choices) returns.
    pub fn set_vm_cost_index(&self, branch: usize, index: Value<'ctx, 'this>) {
        if let Some(emitter) = &self.vm_costs {
            emitter.indexes.borrow_mut().insert(branch, index);
        }
    }

    /// Return the position of the cost `(steps, holes)` among the possible costs of exit `branch`.
    ///
    /// Return `None` when the exit has one cost, so the libfunc selects nothing. If the exit has
    /// several costs and none is equal to `(steps, holes)`, the CASM code is not the expected one
    /// and the function returns [`VmResourcesError::VariableCost`].
    pub fn vm_cost_position(&self, branch: usize, steps: u64, holes: i64) -> Result<Option<u64>> {
        let (Some(emitter), Some(choices)) = (&self.vm_costs, self.vm_cost_choices(branch)) else {
            return Ok(None);
        };
        match choices
            .iter()
            .position(|cost| *cost == Cost { steps, holes })
        {
            Some(position) => Ok(Some(position as u64)),
            None => Err(VmResourcesError::VariableCost(emitter.statement))?,
        }
    }

    /// Select the cost of exit `branch` from conditions. Condition `i` is one bit of the position:
    /// it adds `2^i` when it holds. The function does nothing when the exit has one cost.
    ///
    /// The conditions come from the CASM code of the libfunc. If the exit does not have one cost
    /// for each combination of the conditions, the CASM code is not the expected one and the
    /// function returns [`VmResourcesError::VariableCost`].
    pub fn set_vm_cost_bits(
        &self,
        context: &'ctx Context,
        block: &'this Block<'ctx>,
        branch: usize,
        conditions: &[Value<'ctx, 'this>],
        location: Location<'ctx>,
    ) -> Result<()> {
        let (Some(emitter), Some(choices)) = (&self.vm_costs, self.vm_cost_choices(branch)) else {
            return Ok(());
        };
        if choices.len() != 1 << conditions.len() {
            Err(VmResourcesError::VariableCost(emitter.statement))?;
        }
        let ty = IntegerType::new(context, VM_COST_BITS).into();
        let mut index = block.const_int(context, location, 0, VM_COST_BITS)?;
        for (bit, condition) in conditions.iter().enumerate() {
            let condition = block.extui(*condition, ty, location)?;
            let shift = block.const_int(context, location, bit, VM_COST_BITS)?;
            let condition = block.append_op_result(arith::shli(condition, shift, location))?;
            index = block.append_op_result(arith::ori(index, condition, location))?;
        }
        self.set_vm_cost_index(branch, index);
        Ok(())
    }

    /// Select the cost of exit `branch` of a division of a wide integer by a `u256`.
    ///
    /// The values are the 128-bit limbs that the CASM code tests: the most significant limb of
    /// the quotient, the two limbs of the divisor and the most significant limb of the remainder.
    ///
    /// ## Rule
    ///
    /// - The CASM code takes one more step when the top quotient limb is not zero and is not
    ///   less than the low divisor limb.
    /// - The CASM code takes more steps and leaves fewer holes when the high divisor limb is
    ///   equal to the high remainder limb.
    pub fn set_vm_cost_of_wide_division(
        &self,
        context: &'ctx Context,
        block: &'this Block<'ctx>,
        branch: usize,
        [quotient_top, divisor_lo, divisor_hi, remainder_hi]: [Value<'ctx, 'this>; 4],
        location: Location<'ctx>,
    ) -> Result<()> {
        if self.vm_cost_choices(branch).is_none() {
            return Ok(());
        }
        let zero = block.const_int_from_type(context, location, 0, quotient_top.r#type())?;
        let is_not_zero = block.cmpi(context, CmpiPredicate::Ne, quotient_top, zero, location)?;
        let is_not_less = block.cmpi(
            context,
            CmpiPredicate::Uge,
            quotient_top,
            divisor_lo,
            location,
        )?;
        let extra_step = block.append_op_result(arith::andi(is_not_zero, is_not_less, location))?;
        let high_is_equal = block.cmpi(
            context,
            CmpiPredicate::Eq,
            divisor_hi,
            remainder_hi,
            location,
        )?;
        self.set_vm_cost_bits(
            context,
            block,
            branch,
            &[extra_step, high_is_equal],
            location,
        )
    }

    /// Build the step count and the hole change of exit `branch`. Return `None` when the exit has
    /// no cost.
    fn vm_cost(
        &self,
        block: &'this Block<'ctx>,
        branch: usize,
        location: Location<'ctx>,
    ) -> Result<Option<[Value<'ctx, 'this>; 2]>> {
        let Some(emitter) = &self.vm_costs else {
            return Ok(None);
        };
        let context = emitter.context;
        let constants = |cost: &Cost| -> Result<[Value<'ctx, 'this>; 2]> {
            Ok([
                block.const_int(context, location, cost.steps, VM_COST_BITS)?,
                block.const_int(context, location, cost.holes, VM_COST_BITS)?,
            ])
        };
        match emitter.exits[branch].as_slice() {
            // No path reaches the exit.
            [] => Ok(None),
            [cost] if cost.steps == 0 && cost.holes == 0 => Ok(None),
            [cost] => Ok(Some(constants(cost)?)),
            [first, rest @ ..] => {
                let index = *emitter
                    .indexes
                    .borrow()
                    .get(&branch)
                    .ok_or(VmResourcesError::VariableCost(emitter.statement))?;
                let mut selected = constants(first)?;
                for (position, cost) in rest.iter().enumerate() {
                    let position =
                        block.const_int(context, location, position + 1, VM_COST_BITS)?;
                    let is_selected =
                        block.cmpi(context, CmpiPredicate::Eq, index, position, location)?;
                    for (selected, constant) in selected.iter_mut().zip(constants(cost)?) {
                        *selected = block.append_op_result(arith::select(
                            is_selected,
                            constant,
                            *selected,
                            location,
                        ))?;
                    }
                }
                Ok(Some(selected))
            }
        }
    }

    /// Call the runtime function that adds `cost` to the VM resources of the contract call.
    fn emit_vm_cost(
        &self,
        block: &'this Block<'ctx>,
        cost: [Value<'ctx, 'this>; 2],
        location: Location<'ctx>,
    ) -> Result<()> {
        match &self.vm_costs {
            Some(emitter) => {
                RuntimeBindingsMeta::build_vm_resources_add(emitter.context, block, cost, location)
            }
            None => Ok(()),
        }
    }

    #[cfg(feature = "with-libfunc-profiling")]
    fn push_profiler_frame(
        &self,
        context: &'ctx Context,
        module: &'this Module,
        block: &'this Block<'ctx>,
        location: Location<'ctx>,
    ) -> Result<()> {
        if let Some((profiler_meta, statement_idx, t0)) = self.profiler.as_ref() {
            let t0 = *t0;
            let t1 = profiler_meta.measure_timestamp(context, block, location)?;

            profiler_meta.push_frame(context, module, block, statement_idx.0, t0, t1, location)?;
        }

        Ok(())
    }
}

impl<'ctx> Deref for LibfuncHelper<'ctx, '_> {
    type Target = Module<'ctx>;

    fn deref(&self) -> &Self::Target {
        self.module
    }
}

#[derive(Clone, Copy, Debug)]
pub enum BranchArg<'ctx, 'this> {
    External(Value<'ctx, 'this>),
    Returned(usize),
}

fn increment_builtin_counter<'ctx: 'a, 'a>(
    context: &'ctx Context,
    block: &'ctx Block<'ctx>,
    location: Location<'ctx>,
    value: Value<'ctx, '_>,
) -> crate::error::Result<Value<'ctx, 'a>> {
    increment_builtin_counter_by(context, block, location, value, 1)
}

fn increment_builtin_counter_by<'ctx: 'a, 'a>(
    context: &'ctx Context,
    block: &'ctx Block<'ctx>,
    location: Location<'ctx>,
    value: Value<'ctx, '_>,
    amount: impl Into<BigInt>,
) -> crate::error::Result<Value<'ctx, 'a>> {
    Ok(block.append_op_result(arith::addi(
        value,
        block.const_int(context, location, amount.into(), 64)?,
        location,
    ))?)
}

fn increment_builtin_counter_conditionally_by<'ctx: 'a, 'a>(
    context: &'ctx Context,
    block: &'ctx Block<'ctx>,
    location: Location<'ctx>,
    value_to_inc: Value<'ctx, '_>,
    true_amount: impl Into<BigInt>,
    false_amount: impl Into<BigInt>,
    condition: Value<'ctx, '_>,
) -> crate::error::Result<Value<'ctx, 'a>> {
    let true_amount_value = block.const_int(context, location, true_amount.into(), 64)?;
    let false_amount_value = block.const_int(context, location, false_amount.into(), 64)?;

    let true_incremented =
        block.append_op_result(arith::addi(value_to_inc, true_amount_value, location))?;
    let false_incremented =
        block.append_op_result(arith::addi(value_to_inc, false_amount_value, location))?;

    Ok(block.append_op_result(arith::select(
        condition,
        true_incremented,
        false_incremented,
        location,
    ))?)
}

/// Whether the operand's stored representation is two's-complement signed,
/// so callers know to pick the signed `cmpi` variant over the unsigned one.
///
/// Plain Sierra signed ints (`i8`..`i128`) live as two's complement.
/// Everything else — `u*` and `BoundedInt<L, U>`, which is biased to start at
/// zero regardless of `L`'s sign — is stored as a non-negative integer.
fn is_signed_repr(
    ty: &CoreTypeConcrete,
    registry: &ProgramRegistry<CoreType, CoreLibfunc>,
) -> Result<bool> {
    Ok(ty.integer_range(registry)?.lower < BigInt::ZERO && !ty.is_bounded_int(registry)?)
}

fn build_noop<'ctx, 'this, const N: usize, const PROCESS_BUILTINS: bool>(
    context: &'ctx Context,
    registry: &ProgramRegistry<CoreType, CoreLibfunc>,
    entry: &'this Block<'ctx>,
    location: Location<'ctx>,
    helper: &LibfuncHelper<'ctx, 'this>,
    _metadata: &mut MetadataStorage,
    param_signatures: &[ParamSignature],
) -> Result<()> {
    let mut params = Vec::with_capacity(N);

    #[allow(clippy::needless_range_loop)]
    for i in 0..N {
        let param_ty = registry.get_type(&param_signatures[i].ty)?;
        let mut param_val = entry.argument(i)?.into();

        if PROCESS_BUILTINS
            && param_ty.is_builtin()
            && !matches!(
                param_ty,
                CoreTypeConcrete::BuiltinCosts(_)
                    | CoreTypeConcrete::Coupon(_)
                    | CoreTypeConcrete::GasBuiltin(_)
                    | CoreTypeConcrete::Starknet(StarknetTypeConcrete::System(_))
            )
        {
            param_val = increment_builtin_counter(context, entry, location, param_val)?;
        }

        params.push(param_val);
    }

    helper.br(entry, 0, &params, location)
}

/// This function builds a fake libfunc implementation, by mocking a call to a
/// runtime function.
///
/// Useful to trick MLIR into thinking that it cannot optimize an unimplemented libfunc.
///
/// This function is for debugging only, and should never be used.
#[allow(dead_code)]
pub fn build_mock_libfunc<'ctx, 'this>(
    context: &'ctx Context,
    registry: &ProgramRegistry<CoreType, CoreLibfunc>,
    entry: &'this Block<'ctx>,
    location: Location<'ctx>,
    helper: &LibfuncHelper<'ctx, 'this>,
    metadata: &mut MetadataStorage,
    branch_signatures: &[BranchSignature],
) -> Result<()> {
    let mut args = Vec::new();
    for arg_idx in 0..entry.argument_count() {
        args.push(entry.arg(arg_idx)?);
    }

    let flag_type = IntegerType::new(context, 8).into();
    let ptr_type = llvm::r#type::pointer(context, 0);
    let result_type = llvm::r#type::r#struct(context, &[flag_type, ptr_type], false);

    // Mock a runtime call, and pass all libfunc arguments.
    let result_ptr = build_mock_runtime_call(context, helper, entry, &args, location)?;

    // We read the result as a structure, with a flag and a pointer.
    // The flag determines which libfunc branch should we jump to.
    let result = entry.load(context, location, result_ptr, result_type)?;
    let flag = entry.extract_value(context, location, result, flag_type, 0)?;
    let payload_ptr = entry.extract_value(context, location, result, ptr_type, 1)?;

    let branches_idxs = (0..branch_signatures.len()).collect_vec();

    // We will build one block per branch + a default block, and will use the
    // flag to determine to which block to jump to.

    // We assume that the flag is within the number of branches
    // So the default block will be unreachable.
    let default_block = {
        let block = helper.append_block(Block::new(&[]));
        block.append_operation(llvm::unreachable(location));
        block
    };

    // For each branch, we build a block that will build the return arguments.
    let mut destinations = Vec::new();
    for &branch_idx in &branches_idxs {
        let block = helper.append_block(Block::new(&[]));

        // We build all the required types.
        let mut branch_types = Vec::new();
        for branch_var in &branch_signatures[branch_idx].vars {
            let branch_var_type = registry.build_type(context, helper, metadata, &branch_var.ty)?;
            branch_types.push(branch_var_type);
        }

        // The runtime call payload will be interpreted as a structure with as
        // many pointers as there are output variables.
        let branch_type = llvm::r#type::r#struct(
            context,
            &(0..branch_types.len()).map(|_| ptr_type).collect_vec(),
            false,
        );

        let branch_result = block.load(context, location, payload_ptr, branch_type)?;

        // We load each pointer to get the actual value we want to return.
        let mut branch_results = Vec::new();
        for (var_idx, var_type) in branch_types.iter().enumerate() {
            let var_ptr =
                block.extract_value(context, location, branch_result, ptr_type, var_idx)?;
            let var = block.load(context, location, var_ptr, *var_type)?;

            branch_results.push(var);
        }

        // We jump to the target branch.
        helper.br(block, branch_idx, &branch_results, location)?;

        let operands: &[Value] = &[];
        destinations.push((block, operands));
    }

    // Switch to the target block according to the flag.
    entry.append_operation(cf::switch(
        context,
        &branches_idxs.iter().map(|&x| x as i64).collect_vec(),
        flag,
        flag_type,
        (default_block, &[]),
        &destinations[..],
        location,
    )?);

    Ok(())
}

/// This function builds a fake call to a runtime variable.
///
/// Useful to trick MLIR into thinking that it cannot optimize an unimplemented feature.
///
/// This function is for debugging only, and should never be used.
#[allow(dead_code)]
pub fn build_mock_runtime_call<'c, 'a>(
    context: &'c Context,
    module: &Module,
    block: &'a Block<'c>,
    args: &[Value<'c, 'a>],
    location: Location<'c>,
) -> Result<Value<'c, 'a>> {
    let ptr_type = llvm::r#type::pointer(context, 0);

    // First, declare the global if not declared.
    // This should be added to the `RuntimeBindings` metadata, to ensure that
    // it is declared once per module. Here we use a static for simplicity, but
    // will fail if a single process is used to compile multiple modules.
    static MOCK_RUNTIME_SYMBOL_DECLARED: AtomicBool = AtomicBool::new(false);
    if !MOCK_RUNTIME_SYMBOL_DECLARED.swap(true, Ordering::Relaxed) {
        module.body().append_operation(
            ods::llvm::mlir_global(
                context,
                Region::new(),
                TypeAttribute::new(ptr_type),
                StringAttribute::new(context, "cairo_native__mock"),
                Attribute::parse(context, "#llvm.linkage<weak>")
                    .ok_or(CoreLibfuncBuilderError::ParseAttributeError)?,
                location,
            )
            .into(),
        );
    }

    // Obtain a pointer to the global. The global would contain a pointer to a function.
    let function_ptr_ptr = block.append_op_result(
        ods::llvm::mlir_addressof(
            context,
            ptr_type,
            FlatSymbolRefAttribute::new(context, "cairo_native__mock"),
            location,
        )
        .into(),
    )?;

    // Load the function pointer, and call the function
    let function_ptr = block.load(context, location, function_ptr_ptr, ptr_type)?;
    let result = block.append_op_result(
        OperationBuilder::new("llvm.call", location)
            .add_operands(&[function_ptr])
            .add_operands(args)
            .add_results(&[llvm::r#type::pointer(context, 0)])
            .build()?,
    )?;

    Ok(result)
}
