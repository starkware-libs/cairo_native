#![allow(non_snake_case)]

use crate::{
    starknet::{ArrayAbi, Felt252Abi},
    types::{ec_point::NUM_FELTS as EC_POINT_NUM_FELTS, ec_state::NUM_FELTS as EC_STATE_NUM_FELTS},
    utils::{blake_utils, felt_from_slot, BuiltinCosts},
};
use bumpalo::Bump;
use cairo_lang_sierra_gas::core_libfunc_cost::{
    DICT_SQUASH_REPEATED_ACCESS_COST, DICT_SQUASH_UNIQUE_KEY_COST,
};
use itertools::Itertools;
use lambdaworks_math::field::fields::mersenne31::extensions::Degree4ExtensionField;
use lazy_static::lazy_static;
use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use starknet_curve::curve_params::{
    BETA, PEDERSEN_P0, PEDERSEN_P1, PEDERSEN_P2, PEDERSEN_P3, SHIFT_POINT,
};
use starknet_types_core::{
    curve::{AffinePoint, ProjectivePoint},
    felt::{Felt, NonZeroFelt},
    qm31::QM31,
};
use std::vec::IntoIter;
use std::{
    alloc::Layout,
    cell::{Cell, RefCell},
    collections::{hash_map::Entry, HashMap},
    ffi::{c_int, c_void},
    fs::File,
    io::Write,
    mem::ManuallyDrop,
    os::fd::FromRawFd,
    ptr::{self, null_mut},
};

// Thread-local handle to the per-execution arena (boxes, nullables, arrays).
thread_local! {
pub(crate) static EXECUTION_ARENA: RefCell<Bump> = RefCell::new(Bump::new());

    /// Registry of all FeltDicts created during the current invocation.
    /// Drained during InvocationGuard drop to drop HashMaps (which live on the
    /// system heap and cannot be reclaimed by the arena).
    pub(crate) static DICT_REGISTRY: RefCell<Vec<*mut FeltDict>> = const { RefCell::new(Vec::new()) };
}

/// Compute `floor(sqrt(value))`. The result of each integer square root always
/// fits in the (smaller) output type used by the corresponding libfunc.
pub extern "C" fn cairo_native__u8_square_root(value: u8) -> u8 {
    value.isqrt()
}

/// Compute `floor(sqrt(value))`. See [`cairo_native__u8_square_root`].
pub extern "C" fn cairo_native__u16_square_root(value: u16) -> u8 {
    value.isqrt() as u8
}

/// Compute `floor(sqrt(value))`. See [`cairo_native__u8_square_root`].
pub extern "C" fn cairo_native__u32_square_root(value: u32) -> u16 {
    value.isqrt() as u16
}

/// Compute `floor(sqrt(value))`. See [`cairo_native__u8_square_root`].
pub extern "C" fn cairo_native__u64_square_root(value: u64) -> u32 {
    value.isqrt() as u32
}

/// Compute `floor(sqrt(value))`. See [`cairo_native__u8_square_root`].
pub extern "C" fn cairo_native__u128_square_root(value: u128) -> u64 {
    value.isqrt() as u64
}

/// Compute `floor(sqrt(value))` of the `u256` given by its low and high `u128`
/// limbs. The result always fits in a `u128`.
pub extern "C" fn cairo_native__u256_square_root(lo: u128, hi: u128) -> u128 {
    let value = (BigUint::from(hi) << 128u32) + BigUint::from(lo);
    value
        .sqrt()
        .to_u128()
        .expect("the square root of a u256 always fits in a u128")
}

/// Compute the quotient and the remainder of two unsigned integers of `len` bytes.
///
/// ## Arguments
///
/// The four pointers reference little-endian buffers of `len` bytes. The buffers of the results
/// can be the buffers of the operands.
///
/// ## Why this function exists
///
/// LLVM has no division for integers wider than 128 bits. LLVM expands the division into a loop
/// that computes one bit per iteration, and expands the remainder into a second loop.
///
/// ## Safety
///
/// The pointers must be valid for `len` bytes. The divisor must not be zero.
pub unsafe extern "C" fn cairo_native__uint_div_rem(
    quotient: *mut u8,
    remainder: *mut u8,
    dividend: *const u8,
    divisor: *const u8,
    len: u64,
) {
    let len = len as usize;
    let lhs = BigUint::from_bytes_le(std::slice::from_raw_parts(dividend, len));
    let rhs = BigUint::from_bytes_le(std::slice::from_raw_parts(divisor, len));

    let (q, r) = num_integer::Integer::div_rem(&lhs, &rhs);

    for (dst, value) in [(quotient, q), (remainder, r)] {
        let bytes = value.to_bytes_le();
        let dst = std::slice::from_raw_parts_mut(dst, len);
        dst[..bytes.len()].copy_from_slice(&bytes);
        dst[bytes.len()..].fill(0);
    }
}

/// Compute `(lhs * rhs) mod STARK_PRIME`. Each input buffer is the 32-byte
/// little-endian *canonical* integer; the canonical product is written to `dst`.
///
/// A `Felt` stores its value `v` in Montgomery form: its internal limbs — what
/// we call its *raw* bytes — are `v · R mod p`, with `R = 2^256 mod p`. So:
/// - `from_bytes_le`/`to_bytes_le` convert canonical integer <-> `Felt`, each
///   costing one Montgomery multiplication;
/// - `from_raw`/`to_raw` move the raw (Montgomery-limb) bytes in/out with no
///   conversion at all — they are free.
///
/// The naive `from_bytes_le(a) * from_bytes_le(b)` then `to_bytes_le` is four
/// Montgomery multiplications. Reinterpreting `a`'s canonical bytes as raw
/// Montgomery limbs (`from_raw`) cuts it to two. Tracking the value and the raw
/// bytes of each `Felt` (canonical inputs `a` = `lhs`, `b` = `rhs`):
pub extern "C" fn cairo_native__felt252_mul(dst: &mut [u8; 32], lhs: &[u8; 32], rhs: &[u8; 32]) {
    // value = a * R⁻¹    raw bytes = a              (free: read a as raw limbs)
    let lhs = felt_from_raw_le_bytes(lhs);
    // value = b          raw bytes = b * R          (1 Montgomery mul)
    let rhs = Felt::from_bytes_le(rhs);
    // value = a * b * R⁻¹   raw bytes = a * b        (1 Montgomery mul)
    let product = lhs * rhs;
    // read the raw bytes (= a * b), the canonical product.
    *dst = felt_raw_to_le_bytes(&product);
}

/// Compute `lhs / rhs` in the STARK field, i.e. `lhs * rhs⁻¹ mod STARK_PRIME`,
/// and store the canonical little-endian result in `dst`.
///
/// Mirrors the raw-representation trick in [`cairo_native__felt252_mul`]: the
/// `from_raw`/`to_raw` conversions are free, so only `rhs` pays a Montgomery
/// multiplication. `field_div` flips `rhs`'s exponent, so the `R` factors land
/// exactly as in the multiply case:
/// - `from_raw(canonical(a))` has value `a * R⁻¹` (free),
/// - dividing by `from_bytes_le(b)` (value `b`) gives value `a * b⁻¹ * R⁻¹`,
/// - whose raw representation is exactly the canonical `a / b`, read by `to_raw`.
///
/// `rhs` originates from a `NonZero<felt252>`, so it is guaranteed nonzero and
/// `field_div`'s Montgomery inverse never fails.
pub extern "C" fn cairo_native__felt252_div(dst: &mut [u8; 32], lhs: &[u8; 32], rhs: &[u8; 32]) {
    // value = a * R⁻¹ (free: reinterpret canonical bytes as raw limbs).
    let lhs = felt_from_raw_le_bytes(lhs);
    // value = b (one Montgomery multiplication).
    let rhs = NonZeroFelt::from_felt_unchecked(Felt::from_bytes_le(rhs));
    // value = a * b⁻¹ * R⁻¹, so its raw representation is the canonical `a / b`.
    *dst = felt_raw_to_le_bytes(&lhs.field_div(&rhs));
}

/// Build a `Felt` by interpreting a 32-byte little-endian buffer as the felt's
/// raw internal (Montgomery) representation. The inverse of
/// [`felt_raw_to_le_bytes`]. Zero-cost: no canonical<->Montgomery conversion.
///
/// `Felt::from_raw` takes limbs most-significant-first, while the buffer is
/// little-endian, so the limbs are read least-significant-first then reversed.
fn felt_from_raw_le_bytes(buffer: &[u8; 32]) -> Felt {
    let mut limbs = [0u64; 4];
    for (i, limb) in limbs.iter_mut().enumerate() {
        *limb = u64::from_le_bytes(buffer[i * 8..i * 8 + 8].try_into().unwrap());
    }
    limbs.reverse();
    Felt::from_raw(limbs)
}

/// Little-endian image of a `Felt`'s raw internal (Montgomery) representation.
/// The inverse of [`felt_from_raw_le_bytes`]. Zero-cost.
fn felt_raw_to_le_bytes(value: &Felt) -> [u8; 32] {
    let limbs = value.to_raw_reversed(); // least-significant limb first
    let mut buffer = [0u8; 32];
    for (i, limb) in limbs.iter().enumerate() {
        buffer[i * 8..i * 8 + 8].copy_from_slice(&limb.to_le_bytes());
    }
    buffer
}

/// Allocate `size` bytes with `align` alignment from the per-execution arena.
pub unsafe extern "C" fn cairo_native__arena_alloc(size: u64, align: u64) -> *mut u8 {
    EXECUTION_ARENA.with(|arena| {
        let layout = Layout::from_size_align(size as usize, align as usize)
            .expect("cairo_native__arena_alloc: invalid layout");
        arena.borrow_mut().alloc_layout(layout).as_ptr()
    })
}

lazy_static! {
    pub static ref HALF_PRIME: Felt = Felt::from_dec_str(
        "1809251394333065606848661391547535052811553607665798349986546028067936010240"
    )
    .unwrap();
    pub static ref DICT_GAS_REFUND_PER_ACCESS: u64 =
        (DICT_SQUASH_UNIQUE_KEY_COST.cost() - DICT_SQUASH_REPEATED_ACCESS_COST.cost()) as u64;
}

/// Based on `cairo-lang-runner`'s implementation.
///
/// Source: <https://github.com/starkware-libs/cairo/blob/main/crates/cairo-lang-runner/src/casm_run/mod.rs#L1946-L1948>
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__debug__print(
    target_fd: i32,
    data: *const [u8; 32],
    len: u32,
) -> i32 {
    // Avoid closing `stdout` on all branches.
    let mut target = ManuallyDrop::new(File::from_raw_fd(target_fd));

    let mut items = Vec::with_capacity(len as usize);

    for i in 0..len as usize {
        let mut data = *data.add(i);
        data[31] &= 0x0F; // Filter out first 4 bits (they're outside an i252).

        let value = Felt::from_bytes_le(&data);
        items.push(value);
    }

    let value = format_for_debug(items.into_iter());

    if write!(target, "{}", value).is_err() {
        return 1;
    };

    0
}

/// The number of points in one window of [`PedersenTables`]: one for each non-zero byte value.
const PEDERSEN_WINDOW_SIZE: usize = u8::MAX as usize;
/// The number of bytes of a felt252 that the first base point of an operand covers.
const PEDERSEN_LOW_BYTES: usize = 31;

/// The constant tables of [`pedersen_hash`].
///
/// The Pedersen hash is `SHIFT_POINT + a_low * P0 + a_high * P1 + b_low * P2 + b_high * P3`,
/// where `low` is the 248 least significant bits of an operand and `high` is the other bits.
struct PedersenTables {
    /// One table for each operand. `operands[n][PEDERSEN_WINDOW_SIZE * k + d - 1]` is the point
    /// that byte `k` of operand `n` adds to the hash when the byte has the value `d`.
    operands: [Vec<AffinePoint>; 2],
}

impl PedersenTables {
    fn new() -> Self {
        let operand = |low_base: &AffinePoint, high_base: &AffinePoint| {
            let mut table = Vec::with_capacity(PEDERSEN_WINDOW_SIZE * 32);
            Self::push_windows(&mut table, low_base, PEDERSEN_LOW_BYTES);
            Self::push_windows(&mut table, high_base, 1);
            Self::to_affine(&table)
        };

        Self {
            operands: [
                operand(&PEDERSEN_P0, &PEDERSEN_P1),
                operand(&PEDERSEN_P2, &PEDERSEN_P3),
            ],
        }
    }

    /// Append `window_count` windows of multiples of `base` to `table`.
    ///
    /// Window `k` holds `d * 256^k * base` for each `d` from 1 to 255.
    fn push_windows(table: &mut Vec<ProjectivePoint>, base: &AffinePoint, window_count: usize) {
        let mut window_base = ProjectivePoint::from_affine_unchecked(base.x(), base.y());
        for _ in 0..window_count {
            let mut multiple = window_base.clone();
            for _ in 0..PEDERSEN_WINDOW_SIZE {
                table.push(multiple.clone());
                multiple += &window_base;
            }
            // After 255 additions, `multiple == 256 * window_base`.
            window_base = multiple;
        }
    }

    /// Convert the points to affine coordinates with one field inversion.
    ///
    /// One inversion for each point makes the construction of the tables 10 times slower. No
    /// point is the identity point, because each point is a small multiple of a base point.
    fn to_affine(points: &[ProjectivePoint]) -> Vec<AffinePoint> {
        // `prefixes[i]` is the product of the `z` coordinates of the points before point `i`.
        let mut prefixes = Vec::with_capacity(points.len());
        let mut product = Felt::ONE;
        for point in points {
            prefixes.push(product);
            product *= point.z();
        }

        // `inverse` is the inverse of the product of the `z` coordinates of points `0..=i`.
        let mut inverse = product
            .inverse()
            .expect("the z coordinate of a point that is not the identity is not zero");
        let mut affine_points = vec![AffinePoint::identity(); points.len()];
        for (i, point) in points.iter().enumerate().rev() {
            let z_inverse = inverse * prefixes[i];
            inverse *= point.z();
            affine_points[i] =
                AffinePoint::new_unchecked(point.x() * z_inverse, point.y() * z_inverse);
        }
        affine_points
    }
}

lazy_static! {
    static ref PEDERSEN_TABLES: PedersenTables = PedersenTables::new();
}

/// Compute the Pedersen hash of two felts.
///
/// ## Algorithm
///
/// The function adds one constant point for each non-zero byte of the operands. The reference
/// implementation adds one point for each 4 bits, which is twice the number of additions.
pub fn pedersen_hash(lhs: &Felt, rhs: &Felt) -> Felt {
    let tables = &*PEDERSEN_TABLES;

    let mut sum = ProjectivePoint::from_affine_unchecked(SHIFT_POINT.x(), SHIFT_POINT.y());
    for (operand, table) in [lhs, rhs].into_iter().zip(&tables.operands) {
        for (k, byte) in operand.to_bytes_le().into_iter().enumerate() {
            if byte != 0 {
                sum += &table[PEDERSEN_WINDOW_SIZE * k + byte as usize - 1];
            }
        }
    }

    // The sum is the identity point only if a relation between the base points is known. The
    // reference implementation returns 0 in that case.
    sum.to_affine().map_or(Felt::ZERO, |point| point.x())
}

/// Compute `pedersen(lhs, rhs)` and store it into `dst`.
///
/// All its operands need the values in big endian.
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__pedersen(
    dst: &mut [u8; 32],
    lhs: &[u8; 32],
    rhs: &[u8; 32],
) {
    // Extract arrays from the pointers.
    let mut lhs = *lhs;
    let mut rhs = *rhs;

    lhs[31] &= 0x0F; // Filter out first 4 bits (they're outside an i252).
    rhs[31] &= 0x0F; // Filter out first 4 bits (they're outside an i252).

    // Convert to FieldElement.
    let lhs = Felt::from_bytes_le(&lhs);
    let rhs = Felt::from_bytes_le(&rhs);

    // Compute pedersen hash and copy the result into `dst`.
    *dst = pedersen_hash(&lhs, &rhs).to_bytes_le();
}

/// Compute `hades_permutation(op0, op1, op2)` and replace the operands with the results.
///
/// All operands need the values in big endian.
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__hades_permutation(
    op0: &mut [u8; 32],
    op1: &mut [u8; 32],
    op2: &mut [u8; 32],
) {
    op0[31] &= 0x0F; // Filter out first 4 bits (they're outside an i252).
    op1[31] &= 0x0F; // Filter out first 4 bits (they're outside an i252).
    op2[31] &= 0x0F; // Filter out first 4 bits (they're outside an i252).

    // Convert to FieldElement.
    let mut state = [
        Felt::from_bytes_le(op0),
        Felt::from_bytes_le(op1),
        Felt::from_bytes_le(op2),
    ];

    // Compute Poseidon permutation.
    starknet_types_core::hash::Poseidon::hades_permutation(&mut state);

    // Write back the results.
    *op0 = state[0].to_bytes_le();
    *op1 = state[1].to_bytes_le();
    *op2 = state[2].to_bytes_le();
}

pub unsafe extern "C" fn cairo_native__libfunc__blake_compress(
    out_state: &mut [u32; 8],
    state: &[u32; 8],
    message: &[u32; 16],
    count_bytes: u32,
    finalize: bool,
) {
    let new_state = blake_utils::blake2s_compress(
        state,
        message,
        count_bytes,
        0,
        if finalize { 0xFFFFFFFF } else { 0 },
        0,
    );

    *out_state = new_state;

    // Track blake invocations: Blake doesn't have an implicit counter argument
    // like buffer-based builtins, so we count calls here directly.
    BLAKE_CALL_COUNT.with(|c| c.set(c.get() + 1));
}

/// Felt252 type used in cairo native runtime
#[derive(Debug)]
pub struct FeltDict {
    pub mappings: HashMap<Felt, usize>,

    pub layout: Layout,
    pub elements: *mut (),

    pub count: u64,
}

// No Drop impl — the arena owns the FeltDict struct and elements buffer.
// HashMaps are cleaned up via DICT_REGISTRY during arena reset.

/// Allocate a new dictionary.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__dict_new(size: u64, align: u64) -> *mut FeltDict {
    let dict_ptr = EXECUTION_ARENA.with(|arena| {
        let layout = Layout::new::<FeltDict>();
        arena.borrow_mut().alloc_layout(layout).as_ptr() as *mut FeltDict
    });

    dict_ptr.write(FeltDict {
        mappings: HashMap::default(),
        layout: Layout::from_size_align_unchecked(size as usize, align as usize),
        elements: ptr::null_mut(),
        count: 0,
    });

    DICT_REGISTRY.with(|reg| reg.borrow_mut().push(dict_ptr));

    dict_ptr
}

/// Return a pointer to the entry's value pointer for a given key, inserting a null pointer if not
/// present. Increment the access count.
///
/// The null pointer will be either updated by `felt252_dict_entry_finalize` or removed (along with
/// everything else in the dict) by the entry's drop implementation.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__dict_get(
    dict_ptr: *mut FeltDict,
    key: &[u8; 32],
    value_ptr: *mut *mut c_void,
) -> c_int {
    let dict = &mut *dict_ptr;

    let num_mappings = dict.mappings.len();
    let has_capacity = num_mappings != dict.mappings.capacity();

    let (is_present, index) = match dict.mappings.entry(Felt::from_bytes_le(key)) {
        Entry::Occupied(entry) => (true, *entry.get()),
        Entry::Vacant(entry) => {
            entry.insert(num_mappings);
            (false, num_mappings)
        }
    };

    // Grow the elements buffer if the HashMap grew its capacity.
    if !has_capacity && !is_present {
        let elem_stride = dict.layout.pad_to_align().size();
        let old_size = elem_stride * num_mappings;
        let new_size = elem_stride * dict.mappings.capacity();

        dict.elements = EXECUTION_ARENA.with(|arena| {
            let layout = Layout::from_size_align_unchecked(new_size, dict.layout.align());
            let new_ptr = arena
                .borrow_mut()
                .alloc_layout(layout)
                .as_ptr()
                .cast::<()>();
            if !dict.elements.is_null() && old_size > 0 {
                std::ptr::copy_nonoverlapping(
                    dict.elements.cast::<u8>(),
                    new_ptr.cast::<u8>(),
                    old_size,
                );
            }
            new_ptr
        });
    }

    *value_ptr = dict
        .elements
        .byte_add(dict.layout.pad_to_align().size() * index)
        .cast();

    dict.count += 1;

    is_present as c_int
}

/// Creates an array (Array<(felt252, T, T)>) by iterating the dictionary.
unsafe fn create_dict_entries_array(dict: &mut FeltDict) -> ArrayAbi<c_void> {
    let len = dict.mappings.len();
    if len == 0 {
        return ArrayAbi {
            ptr: null_mut(),
            since: 0,
            until: 0,
            capacity: 0,
        };
    }

    // Get elements sizes for memory allocation
    let tuple_layout = Layout::new::<Felt252Abi>()
        .extend(dict.layout)
        .expect("Should be posible to extend Felt252Abi layout")
        .0
        .extend(dict.layout)
        .expect("Should be able to extend with the last tuple element")
        .0;
    let tuple_stride = tuple_layout.pad_to_align().size();

    // Allocate data from the arena (no inline prefix)
    let data_ptr = cairo_native__arena_alloc(
        (tuple_stride * dict.mappings.len()) as u64,
        tuple_layout.align() as u64,
    );
    let mut work_ptr = data_ptr;

    // Get the stride for the inner types of the tuple
    let key_size = Layout::new::<Felt252Abi>().pad_to_align().size();
    let element_size = dict.layout.pad_to_align().size();

    for (key, elem_index) in dict.mappings.iter().sorted() {
        let key_ptr = work_ptr as *mut [u8; 32];
        let default_value_ptr = work_ptr.byte_add(key_size);
        let final_value_ptr = default_value_ptr.byte_add(element_size);
        work_ptr = work_ptr.byte_add(tuple_stride);

        *key_ptr = key.to_bytes_le();
        default_value_ptr.write_bytes(0, element_size);
        let value = dict.elements.byte_add(element_size * elem_index) as *mut u8;
        final_value_ptr.copy_from_nonoverlapping(value, element_size);
    }

    ArrayAbi {
        ptr: data_ptr.cast(),
        since: 0,
        until: len as u32,
        capacity: len as u32,
    }
}

/// Fills each of the tuples in the array with the corresponding content.
///
/// Receives a pointer to the dictionary and moves its entries into the given uninitialized array of
/// (felt252, T, T) tuples.  The dictionary is iterated and for each element, a tuple is filled with the key
/// and the value.
///
/// # Caveats
///
/// Each tuple has the form (felt252, T, T) = (key, first_value, last_value). 'last_value' is represents
/// the value of the element in the dictionary and 'first_value' is always the zero-value of T.
pub unsafe extern "C" fn cairo_native__dict_into_entries(
    dict_ptr: *mut FeltDict,
    array_ptr: *mut ArrayAbi<c_void>,
) {
    let dict = &mut *dict_ptr;

    let arr = create_dict_entries_array(dict);
    *array_ptr = arr;
}

/// VM cost of the helper code of `felt252_dict_squash` for a dictionary with no access, as
/// (steps, memory holes).
const DICT_SQUASH_EMPTY_VM_COST: (u64, i64) = (37, 2);
/// VM cost of the helper code of `felt252_dict_squash` that does not depend on the accesses, as
/// (steps, memory holes).
const DICT_SQUASH_BASE_VM_COST: (u64, i64) = (36, 1);
/// VM steps of the helper code for each key.
const DICT_SQUASH_KEY_VM_STEPS: u64 = 31;
/// VM steps of the helper code for each access after the first access of a key.
const DICT_SQUASH_REPEATED_ACCESS_VM_STEPS: u64 = 9;
/// VM steps that the helper code saves when a key does not fit in 128 bits. The helper then
/// does not range check the first key.
const DICT_SQUASH_BIG_KEYS_SAVED_VM_STEPS: u64 = 2;
/// Added VM cost of the order check of two adjacent big keys `a < b`, as (steps, memory holes).
/// The check uses two of the arcs `0 -> a`, `a -> b` and `b -> PRIME - 1`. The second value is
/// the cost when the check does not use the last arc.
const DICT_SQUASH_BIG_KEY_PAIR_VM_COSTS: [(u64, i64); 2] = [(15, 0), (13, 1)];

/// Return the VM steps and the VM memory holes of the helper code of `felt252_dict_squash`.
///
/// The helper code is the CASM code that the squash statement calls. The cost table of the
/// contract counts the rest of the statement.
///
/// ## Derivation
///
/// The values come from the instructions on each path of the helper code. The helper code is
/// the same in each contract. The test `test_contract_vm_resources` compares the result with
/// the Cairo VM.
fn dict_squash_vm_cost(dict: &FeltDict) -> (u64, i64) {
    if dict.count == 0 {
        return DICT_SQUASH_EMPTY_VM_COST;
    }
    let unique_keys = dict.mappings.len() as u64;
    let (mut steps, mut holes) = DICT_SQUASH_BASE_VM_COST;
    steps += DICT_SQUASH_KEY_VM_STEPS * unique_keys
        + DICT_SQUASH_REPEATED_ACCESS_VM_STEPS * dict.count.saturating_sub(unique_keys);

    let u128_max = Felt::from(u128::MAX);
    if dict.mappings.keys().any(|key| *key > u128_max) {
        steps -= DICT_SQUASH_BIG_KEYS_SAVED_VM_STEPS;
        let mut keys: Vec<&Felt> = dict.mappings.keys().collect();
        keys.sort_unstable();
        for pair in keys.windows(2) {
            let (low, high) = (*pair[0], *pair[1]);
            // The VM does not use the longest arc. The last arc wins a tie.
            let last_arc = Felt::MAX - high;
            let last_arc_is_longest = last_arc >= low && last_arc >= high - low;
            let (pair_steps, pair_holes) =
                DICT_SQUASH_BIG_KEY_PAIR_VM_COSTS[usize::from(last_arc_is_longest)];
            steps += pair_steps;
            holes += pair_holes;
        }
    }
    (steps, holes)
}

/// Simulates the felt252_dict_squash libfunc.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__dict_squash(
    dict_ptr: *const FeltDict,
    range_check_ptr: &mut u64,
    gas_ptr: &mut u64,
) {
    let dict = &*dict_ptr;

    // A contract without a VM resource table does not read the VM resources.
    let (vm_steps, vm_holes) = dict_squash_vm_cost(dict);
    cairo_native__vm_resources_add(vm_steps, vm_holes);

    *gas_ptr +=
        (dict.count.saturating_sub(dict.mappings.len() as u64)) * *DICT_GAS_REFUND_PER_ACCESS;

    // Squashing a dictionary always uses the range check builtin at least twice.
    // https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L131-L136
    *range_check_ptr += 2;

    let u128_max = Felt::from(u128::MAX);
    let no_big_keys = dict.mappings.keys().all(|key| *key <= u128_max);
    let number_of_keys = dict.mappings.len() as u64;

    // How we update the range check depends on whether we have any big key or not.
    // - If there are no big keys, every unique key increases the range check by 3.
    // - If there are big keys:
    //   - the first unique key increases the range check by 2.
    //   - the remaining unique keys increase the range check by 6.

    // The sierra-to-casm implementation calls the `SquashDict` after some initial validation.
    // https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L159
    //
    // For each unique key, the `SquashDictInner` function is called, which
    // loops over all accesses to that key. At the end, the function calls
    // itself recursively until all keys have been iterated.

    // If there are no big keys, the first range check usage is done by the
    // caller of the inner function, which implies that it appears in two places:
    // 1a. Once in `SquashDict`, right before calling the inner function for the first time.
    //     https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L326
    // 1b. Once at the end of `SquashDictInner`, right before recursing.
    //     https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L507
    if no_big_keys {
        *range_check_ptr += number_of_keys;
    }

    // The next two range check usages are done always inside of the inner
    // function (regardless of whether we have big keys or not).
    // 2.  https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L416
    // 3.  https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L480
    *range_check_ptr += 2 * number_of_keys;

    // If there are big keys, then we use the range check 4 additional times per key, except for the first key.
    // https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs#L669-L674
    if !no_big_keys && number_of_keys > 1 {
        *range_check_ptr += 4 * (number_of_keys - 1);
    }

    // For each non unique accessed key, we increase the range check an additional time.
    // https://github.com/starkware-libs/cairo/blob/v2.12.0-dev.1/crates/cairo-lang-sierra-to-casm/src/invocations/felt252_dict.rs?plain=1#L602
    *range_check_ptr += dict.count.saturating_sub(dict.mappings.len() as u64);
}

/// The number of factors of 2 in `STARK_PRIME - 1`.
const SQRT_TWO_ADICITY: usize = 192;
/// The odd factor of `STARK_PRIME - 1`: `STARK_PRIME - 1 == SQRT_ODD_FACTOR << SQRT_TWO_ADICITY`.
const SQRT_ODD_FACTOR: u128 = (1 << 59) + 17;
/// The number of bits in one digit of the discrete logarithm.
const SQRT_WINDOW_BITS: usize = 8;
/// The number of values of one digit.
const SQRT_WINDOW_SIZE: usize = 1 << SQRT_WINDOW_BITS;
/// The number of digits of the discrete logarithm.
const SQRT_DIGIT_COUNT: usize = SQRT_TWO_ADICITY / SQRT_WINDOW_BITS;

/// The constant tables of [`felt252_sqrt`].
///
/// `g` is a generator of the subgroup of order `2^SQRT_TWO_ADICITY`.
struct Felt252SqrtTables {
    /// `neg_powers[k][d] == g^(-d * 2^(SQRT_WINDOW_BITS * k))`.
    neg_powers: Vec<[Felt; SQRT_WINDOW_SIZE]>,
    /// Maps `g^(d * 2^(SQRT_TWO_ADICITY - SQRT_WINDOW_BITS))` to `d`.
    digit_by_power: HashMap<Felt, u8>,
}

impl Felt252SqrtTables {
    fn new() -> Self {
        // 3 is not a square in the STARK field. Thus `3^SQRT_ODD_FACTOR` generates the subgroup.
        let generator = Felt::THREE.pow(SQRT_ODD_FACTOR);
        let mut base = generator
            .inverse()
            .expect("the generator of the subgroup is not zero");

        let mut neg_powers = Vec::with_capacity(SQRT_DIGIT_COUNT);
        for _ in 0..SQRT_DIGIT_COUNT {
            let mut row = [Felt::ONE; SQRT_WINDOW_SIZE];
            for d in 1..SQRT_WINDOW_SIZE {
                row[d] = row[d - 1] * base;
            }
            neg_powers.push(row);
            // `row[SQRT_WINDOW_SIZE - 1] * base == base^SQRT_WINDOW_SIZE`.
            base *= row[SQRT_WINDOW_SIZE - 1];
        }

        // The inverse of the last row gives the elements of order `SQRT_WINDOW_SIZE`:
        // `g^(d * 2^184) == g^(-(256 - d) * 2^184)`.
        let last_row = &neg_powers[SQRT_DIGIT_COUNT - 1];
        let digit_by_power = (0..SQRT_WINDOW_SIZE)
            .map(|d| (last_row[(SQRT_WINDOW_SIZE - d) % SQRT_WINDOW_SIZE], d as u8))
            .collect();

        Self {
            neg_powers,
            digit_by_power,
        }
    }
}

lazy_static! {
    static ref FELT252_SQRT_TABLES: Felt252SqrtTables = Felt252SqrtTables::new();
}

/// Compute a square root of `value` in the STARK field.
///
/// Returns `None` if `value` is not a square. The sign of the result is not specified.
///
/// ## Algorithm
///
/// `STARK_PRIME - 1` has 192 factors of 2. The Tonelli-Shanks algorithm then needs thousands of
/// multiplications. This function computes the discrete logarithm of `value^SQRT_ODD_FACTOR` in
/// the subgroup of order `2^192` one byte at a time, with constant tables. The cost is
/// approximately 600 multiplications.
pub fn felt252_sqrt(value: &Felt) -> Option<Felt> {
    if *value == Felt::ZERO {
        return Some(Felt::ZERO);
    }
    let tables = &*FELT252_SQRT_TABLES;

    // `candidate^2 == value * tail`, and `tail` is in the subgroup of order `2^192`.
    let half_power = value.pow((SQRT_ODD_FACTOR - 1) / 2);
    let candidate = value * half_power;
    let tail = candidate * half_power;

    // `tail_powers[k] == tail^(2^(SQRT_WINDOW_BITS * k))`.
    let mut tail_powers = [tail; SQRT_DIGIT_COUNT];
    for k in 1..SQRT_DIGIT_COUNT {
        let mut power = tail_powers[k - 1];
        for _ in 0..SQRT_WINDOW_BITS {
            power = power * power;
        }
        tail_powers[k] = power;
    }

    // Find the digits of `log`, where `tail == g^log`. The least significant digit comes first.
    // To find digit `i`, remove the known digits from `tail` and raise the result to a power
    // that leaves an element of order `SQRT_WINDOW_SIZE`.
    let mut digits = [0u8; SQRT_DIGIT_COUNT];
    for i in 0..SQRT_DIGIT_COUNT {
        let shift = SQRT_DIGIT_COUNT - 1 - i;
        let mut power = tail_powers[shift];
        for j in 0..i {
            power *= tables.neg_powers[shift + j][digits[j] as usize];
        }
        digits[i] = *tables.digit_by_power.get(&power)?;
    }

    // `value` is a square only if `log` is even.
    if digits[0] & 1 == 1 {
        return None;
    }

    // Multiply `candidate` by `g^(-log / 2)`.
    let mut root = candidate;
    for j in 0..SQRT_DIGIT_COUNT {
        let carry = digits
            .get(j + 1)
            .map_or(0, |next| (next & 1) << (SQRT_WINDOW_BITS - 1));
        root *= tables.neg_powers[j][((digits[j] >> 1) | carry) as usize];
    }
    Some(root)
}

/// Compute `ec_point_from_x_nz(x)` and store it.
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__ec__ec_point_from_x_nz(
    point_ptr: &mut [[u8; 32]; EC_POINT_NUM_FELTS],
) -> bool {
    let x = felt_from_slot(&point_ptr[0]);

    // https://github.com/starkware-libs/cairo/blob/aaad921bba52e729dc24ece07fab2edf09ccfa15/crates/cairo-lang-sierra-to-casm/src/invocations/ec.rs#L63

    let x2 = x * x;
    let x3 = x2 * x;
    let alpha_x_plus_beta = x + BETA;
    let rhs = x3 + alpha_x_plus_beta;
    // https://github.com/starkware-libs/cairo/blob/9b603b88c2e5a98eec1bb8f323260b7765e94911/crates/cairo-lang-runner/src/casm_run/mod.rs#L1825
    // If `rhs` is not a square, no point has this `x` coordinate.
    let Some(y) = felt252_sqrt(&rhs) else {
        return false;
    };
    let y = y.min(-y);

    match AffinePoint::new(x, y) {
        Ok(point) => {
            point_ptr[1] = point.y().to_bytes_le();
            true
        }
        Err(_) => false,
    }
}

/// Compute `ec_point_try_new_nz(x)`.
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__ec__ec_point_try_new_nz(
    point_ptr: &mut [[u8; 32]; EC_POINT_NUM_FELTS],
) -> bool {
    let x = felt_from_slot(&point_ptr[0]);
    let y = felt_from_slot(&point_ptr[1]);

    match AffinePoint::new(x, y) {
        Ok(point) => {
            point_ptr[0] = point.x().to_bytes_le();
            point_ptr[1] = point.y().to_bytes_le();
            true
        }
        Err(_) => false,
    }
}

/// Read an `EcState` from its native projective representation `[X, Y, Z]`.
///
/// Uses the unchecked constructor because the coordinates must already describe a
/// valid state; see [`crate::types::ec_state`] for the representation contract.
fn ec_read_state(state_ptr: &[[u8; 32]; EC_STATE_NUM_FELTS]) -> ProjectivePoint {
    ProjectivePoint::new_unchecked(
        felt_from_slot(&state_ptr[0]),
        felt_from_slot(&state_ptr[1]),
        felt_from_slot(&state_ptr[2]),
    )
}

/// Write an `EcState` back in its native projective representation.
fn ec_write_state(state_ptr: &mut [[u8; 32]; EC_STATE_NUM_FELTS], state: &ProjectivePoint) {
    state_ptr[0] = state.x().to_bytes_le();
    state_ptr[1] = state.y().to_bytes_le();
    state_ptr[2] = state.z().to_bytes_le();
}

/// Compute `ec_state_add(state, point)` and store the state back.
///
/// The state stays projective, so no modular inversion happens here — that cost is
/// paid once, in [`cairo_native__libfunc__ec__ec_state_try_finalize_nz`].
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__ec__ec_state_add(
    state_ptr: &mut [[u8; 32]; EC_STATE_NUM_FELTS],
    point_ptr: &[[u8; 32]; EC_POINT_NUM_FELTS],
) {
    let mut state = ec_read_state(state_ptr);
    let point = ProjectivePoint::from_affine_unchecked(
        felt_from_slot(&point_ptr[0]),
        felt_from_slot(&point_ptr[1]),
    );

    state += &point;
    ec_write_state(state_ptr, &state);
}

/// The number of scalar bits that [`ec_scalar_mul`] handles in one step.
const EC_SCALAR_MUL_WINDOW_BITS: usize = 4;

/// Multiply a point of the STARK curve by a scalar.
///
/// ## Algorithm
///
/// The function handles 4 bits of the scalar in one step, with a table of the first 15
/// multiples of the point. The function does the same number of doublings as the binary method,
/// but approximately half of the additions.
fn ec_scalar_mul(point: &ProjectivePoint, scalar: &Felt) -> ProjectivePoint {
    // `multiples[i] == i * point`.
    let mut multiples = vec![ProjectivePoint::identity(), point.clone()];
    for i in 2..(1 << EC_SCALAR_MUL_WINDOW_BITS) {
        multiples.push(if i % 2 == 0 {
            multiples[i / 2].double()
        } else {
            &multiples[i - 1] + point
        });
    }

    let mut result = ProjectivePoint::identity();
    // Do not double the identity point. The leading digits of a small scalar are 0.
    let mut is_identity = true;
    for byte in scalar.to_bytes_be() {
        for digit in [byte >> EC_SCALAR_MUL_WINDOW_BITS, byte & 0x0F] {
            if !is_identity {
                for _ in 0..EC_SCALAR_MUL_WINDOW_BITS {
                    result = result.double();
                }
            }
            if digit != 0 {
                result += &multiples[digit as usize];
                is_identity = false;
            }
        }
    }
    result
}

/// Compute `ec_state_add_mul(state, scalar, point)` and store the state back.
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__ec__ec_state_add_mul(
    state_ptr: &mut [[u8; 32]; EC_STATE_NUM_FELTS],
    scalar_ptr: &[u8; 32],
    point_ptr: &[[u8; 32]; EC_POINT_NUM_FELTS],
) {
    let mut state = ec_read_state(state_ptr);
    let point = ProjectivePoint::from_affine_unchecked(
        felt_from_slot(&point_ptr[0]),
        felt_from_slot(&point_ptr[1]),
    );

    state += &ec_scalar_mul(&point, &felt_from_slot(scalar_ptr));
    ec_write_state(state_ptr, &state);
}

/// Compute `ec_state_try_finalize_nz(state)` and store the result.
///
/// # Panics
///
/// This function will panic if either operand is out of range for a felt.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__ec__ec_state_try_finalize_nz(
    point_ptr: &mut [[u8; 32]; EC_POINT_NUM_FELTS],
    state_ptr: &[[u8; 32]; EC_STATE_NUM_FELTS],
) -> bool {
    // The only modular inversion in the whole `EcState` pipeline. `to_affine`
    // fails exactly when `Z == 0`, so normalising and testing for the point at
    // infinity are the same operation.
    match ec_read_state(state_ptr).to_affine() {
        Ok(point) => {
            point_ptr[0] = point.x().to_bytes_le();
            point_ptr[1] = point.y().to_bytes_le();
            true
        }
        Err(_) => {
            // The caller loads `point_ptr` unconditionally, so leave it defined.
            *point_ptr = [[0u8; 32]; EC_POINT_NUM_FELTS];
            false
        }
    }
}

/// Compute `qm31_add(qm31, qm31)` and store the result.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__qm31__qm31_add(
    lhs: &[u32; 4],
    rhs: &[u32; 4],
    res: &mut [u32; 4],
) {
    // We can use this way of creating the QM31 since we already know from cairo that the
    // coefficients will never be more than 31 bits wide
    let lhs = QM31(Degree4ExtensionField::const_from_coefficients(
        lhs[0], lhs[1], lhs[2], lhs[3],
    ));
    let rhs = QM31(Degree4ExtensionField::const_from_coefficients(
        rhs[0], rhs[1], rhs[2], rhs[3],
    ));

    *res = qm31_to_representative_coefficients(lhs + rhs);
}

/// Compute `qm31_sub(qm31, qm31)` and store the result.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__qm31__qm31_sub(
    lhs: &[u32; 4],
    rhs: &[u32; 4],
    res: &mut [u32; 4],
) {
    // We can use this way of creating the QM31 since we already know from cairo that the
    // coefficients will never be more than 31 bits wide
    let lhs = QM31(Degree4ExtensionField::const_from_coefficients(
        lhs[0], lhs[1], lhs[2], lhs[3],
    ));
    let rhs = QM31(Degree4ExtensionField::const_from_coefficients(
        rhs[0], rhs[1], rhs[2], rhs[3],
    ));

    *res = qm31_to_representative_coefficients(lhs - rhs);
}

/// Compute `qm31_mul(qm31, qm31)` and store the result.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__qm31__qm31_mul(
    lhs: &[u32; 4],
    rhs: &[u32; 4],
    res: &mut [u32; 4],
) {
    // We can use this way of creating the QM31 since we already know from cairo that the
    // coefficients will never be more than 31 bits wide
    let lhs = QM31(Degree4ExtensionField::const_from_coefficients(
        lhs[0], lhs[1], lhs[2], lhs[3],
    ));
    let rhs = QM31(Degree4ExtensionField::const_from_coefficients(
        rhs[0], rhs[1], rhs[2], rhs[3],
    ));

    *res = qm31_to_representative_coefficients(lhs * rhs);
}

/// Compute `qm31_div(qm31, qm31)` and store the result.
///
/// # Safety
///
/// This function is intended to be called from MLIR, deals with pointers, and is therefore
/// definitely unsafe to use manually.
pub unsafe extern "C" fn cairo_native__libfunc__qm31__qm31_div(
    lhs: &[u32; 4],
    rhs: &[u32; 4],
    res: &mut [u32; 4],
) {
    // We can use this way of creating the QM31 since we already know from cairo that the
    // coefficients will never be more than 31 bits wide
    let lhs = QM31(Degree4ExtensionField::const_from_coefficients(
        lhs[0], lhs[1], lhs[2], lhs[3],
    ));
    let rhs = QM31(Degree4ExtensionField::const_from_coefficients(
        rhs[0], rhs[1], rhs[2], rhs[3],
    ));

    // SAFETY: An error would be triggered here only if rhs is zero. However, in the QM31 division libfunc, the divisor
    // is of type NonZero<qm31> which ensures that we are not falling into the error case.
    *res = qm31_to_representative_coefficients((lhs / rhs).expect("rhs should not be a QM31 0"));
}

thread_local! {
    pub(crate) static BUILTIN_COSTS: Cell<BuiltinCosts> = const {
        // These default values shouldn't be accessible, they will be overriden before entering
        // compiled code.
        Cell::new(BuiltinCosts {
            r#const: 0,
            pedersen: 0,
            bitwise: 0,
            ecop: 0,
            poseidon: 0,
            add_mod: 0,
            mul_mod: 0,
            blake: 0,
        })
    };

    /// Global counter for blake builtin calls.
    /// Unlike buffer-based builtins (Pedersen, etc.), Blake is a VM opcode without
    /// an implicit counter argument. This global counter is incremented by the
    /// Blake libfuncs (blake2s_compress, blake2s_finalize) on each invocation.
    pub(crate) static BLAKE_CALL_COUNT: Cell<u64> = const { Cell::new(0) };

    /// VM steps and VM memory holes of the contract call that runs on this thread.
    ///
    /// The contract executor saves and clears the pair before a call and restores the pair after
    /// the call. A nested contract call on the same thread then has its own count.
    pub(crate) static VM_RESOURCES: Cell<(u64, i64)> = const { Cell::new((0, 0)) };
}

/// Add the cost of one statement exit to the VM resources of the current contract call.
///
/// Compiled code calls this function only when the contract has a VM resource table.
pub extern "C" fn cairo_native__vm_resources_add(steps: u64, holes: i64) {
    VM_RESOURCES.with(|resources| {
        let (total_steps, total_holes) = resources.get();
        resources.set((
            total_steps.wrapping_add(steps),
            total_holes.wrapping_add(holes),
        ));
    });
}

// TODO: This is already implemented on types-rs but there is no release
// that contains it. It should be deleted when bumping to a new version
// and use the .to_coefficients() method from QM31 instead.
pub fn qm31_to_representative_coefficients(qm31: QM31) -> [u32; 4] {
    // Take CM31 coordinates from QM31.
    let [a, b] = qm31.0.value();

    // Take M31 coordinates from both CM31.
    let [c1, c2] = a.value();
    let [c3, c4] = b.value();

    [
        c1.representative(),
        c2.representative(),
        c3.representative(),
        c4.representative(),
    ]
}

/// Get the costs builtin from the internal thread local.
pub extern "C" fn cairo_native__get_costs_builtin() -> *const [u64; 8] {
    BUILTIN_COSTS.with(|x| x.as_ptr()) as *const [u64; 8]
}

// Utility methods for the print runtime function

/// Formats the given felts as a debug string.
fn format_for_debug(mut felts: IntoIter<Felt>) -> String {
    let mut items = Vec::new();
    while let Some(item) = format_next_item(&mut felts) {
        items.push(item);
    }
    if let [item] = &items[..] {
        if item.is_string {
            return item.item.clone();
        }
    }
    items
        .into_iter()
        .map(|item| {
            if item.is_string {
                format!("{}\n", item.item)
            } else {
                format!("[DEBUG]\t{}\n", item.item)
            }
        })
        .join("")
}

/// A formatted string representation of anything formattable (e.g. ByteArray, felt, short-string).
pub struct FormattedItem {
    /// The formatted string representing the item.
    item: String,
    /// Whether the item is a string.
    is_string: bool,
}
impl FormattedItem {
    /// Returns the formatted item as is.
    #[must_use]
    pub fn get(self) -> String {
        self.item
    }
    /// Wraps the formatted item with quote, if it's a string. Otherwise returns it as is.
    #[must_use]
    pub fn quote_if_string(self) -> String {
        if self.is_string {
            format!("\"{}\"", self.item)
        } else {
            self.item
        }
    }
}

pub const BYTE_ARRAY_MAGIC: &str =
    "46a6158a16a947e5916b2a2ca68501a45e93d7110e81aa2d6438b1c57c879a3";
pub const BYTES_IN_WORD: usize = 31;

/// Formats a string or a short string / `felt252`. Returns the formatted string and a boolean
/// indicating whether it's a string. If can't format the item, returns None.
pub fn format_next_item<T>(values: &mut T) -> Option<FormattedItem>
where
    T: Iterator<Item = Felt> + Clone,
{
    let first_felt = values.next()?;

    if first_felt == Felt::from_hex(BYTE_ARRAY_MAGIC).unwrap() {
        if let Some(string) = try_format_string(values) {
            return Some(FormattedItem {
                item: string,
                is_string: true,
            });
        }
    }
    Some(FormattedItem {
        item: format_short_string(&first_felt),
        is_string: false,
    })
}

/// Formats a `Felt252`, as a short string if possible.
fn format_short_string(value: &Felt) -> String {
    let hex_value = value.to_biguint();
    match as_cairo_short_string(value) {
        Some(as_string) => format!("{hex_value:#x} ('{as_string}')"),
        None => format!("{hex_value:#x}"),
    }
}

/// Tries to format a string, represented as a sequence of `Felt252`s.
/// If the sequence is not a valid serialization of a `ByteArray`, returns None and doesn't change the
/// given iterator (`values`).
fn try_format_string<T>(values: &mut T) -> Option<String>
where
    T: Iterator<Item = Felt> + Clone,
{
    // Clone the iterator and work with the clone. If the extraction of the string is successful,
    // change the original iterator to the one we worked with. If not, continue with the
    // original iterator at the original point.
    let mut cloned_values_iter = values.clone();

    let num_full_words = cloned_values_iter.next()?.to_usize()?;
    let full_words = cloned_values_iter
        .by_ref()
        .take(num_full_words)
        .collect_vec();
    let pending_word = cloned_values_iter.next()?;
    let pending_word_len = cloned_values_iter.next()?.to_usize()?;

    let full_words_string = full_words
        .into_iter()
        .map(|word| as_cairo_short_string_ex(&word, BYTES_IN_WORD))
        .collect::<Option<Vec<String>>>()?
        .join("");
    let pending_word_string = as_cairo_short_string_ex(&pending_word, pending_word_len)?;

    // Extraction was successful, change the original iterator to the one we worked with.
    *values = cloned_values_iter;

    Some(format!("{full_words_string}{pending_word_string}"))
}

/// Converts a bigint representing a felt252 to a Cairo short-string.
#[must_use]
pub fn as_cairo_short_string(value: &Felt) -> Option<String> {
    let mut as_string = String::default();
    let mut is_end = false;
    for byte in value.to_biguint().to_bytes_be() {
        if byte == 0 {
            is_end = true;
        } else if is_end {
            return None;
        } else if byte.is_ascii_graphic() || byte.is_ascii_whitespace() {
            as_string.push(byte as char);
        } else {
            return None;
        }
    }
    Some(as_string)
}

/// Converts a bigint representing a felt252 to a Cairo short-string of the given length.
/// Nulls are allowed and length must be <= 31.
#[must_use]
pub fn as_cairo_short_string_ex(value: &Felt, length: usize) -> Option<String> {
    if length == 0 {
        return if value.is_zero() {
            Some(String::new())
        } else {
            None
        };
    }
    if length > 31 {
        // A short string can't be longer than 31 bytes.
        return None;
    }

    // We pass through biguint as felt252.to_bytes_be() does not trim leading zeros.
    let bytes = value.to_biguint().to_bytes_be();
    let bytes_len = bytes.len();
    if bytes_len > length {
        // `value` has more bytes than expected.
        return None;
    }

    let mut as_string = String::new();
    for byte in bytes {
        if byte == 0 {
            as_string.push_str(r"\0");
        } else if byte.is_ascii_graphic() || byte.is_ascii_whitespace() {
            as_string.push(byte as char);
        } else {
            as_string.push_str(format!(r"\x{:02x}", byte).as_str());
        }
    }

    // `to_bytes_be` misses starting nulls. Prepend them as needed.
    let missing_nulls = length - bytes_len;
    as_string.insert_str(0, &r"\0".repeat(missing_nulls));

    Some(as_string)
}

#[cfg(test)]
mod tests {
    use starknet_types_core::hash::StarkHash;
    proptest::proptest! {
        /// The table-based hash must agree with the reference hash.
        #[test]
        fn pedersen_hash_matches_reference(
            lhs in proptest::prelude::any::<[u8; 32]>(),
            rhs in proptest::prelude::any::<[u8; 32]>(),
            small in proptest::prelude::any::<bool>(),
        ) {
            let lhs = Felt::from_bytes_le(&lhs);
            let rhs = if small { Felt::from(rhs[0] as u64) } else { Felt::from_bytes_le(&rhs) };

            let expected = starknet_types_core::hash::Pedersen::hash(&lhs, &rhs);
            let actual = pedersen_hash(&lhs, &rhs);
            println!("lhs = {lhs:#x}, rhs = {rhs:#x}, expected = {expected:#x}, actual = {actual:#x}");
            proptest::prop_assert_eq!(actual, expected);
        }
    }

    #[test]
    fn pedersen_hash_edge_cases() {
        for (lhs, rhs) in [
            (Felt::ZERO, Felt::ZERO),
            (Felt::ONE, Felt::ZERO),
            (Felt::ZERO, Felt::ONE),
            (Felt::MAX, Felt::MAX),
        ] {
            let expected = starknet_types_core::hash::Pedersen::hash(&lhs, &rhs);
            let actual = pedersen_hash(&lhs, &rhs);
            println!(
                "lhs = {lhs:#x}, rhs = {rhs:#x}, expected = {expected:#x}, actual = {actual:#x}"
            );
            assert_eq!(actual, expected);
        }
    }

    proptest::proptest! {
        /// The windowed multiplication must give the same point as the reference multiplication.
        #[test]
        fn ec_scalar_mul_matches_reference(
            scalar_bytes in proptest::prelude::any::<[u8; 32]>(),
            point_scalar in 1u64..,
            small in proptest::prelude::any::<bool>(),
        ) {
            let generator = AffinePoint::generator();
            let generator = ProjectivePoint::from_affine_unchecked(generator.x(), generator.y());
            let point = &generator * Felt::from(point_scalar);
            let scalar = if small {
                Felt::from(scalar_bytes[0] as u64)
            } else {
                Felt::from_bytes_le(&scalar_bytes)
            };

            let expected = (&point * scalar).to_affine().ok();
            let actual = ec_scalar_mul(&point, &scalar).to_affine().ok();
            println!("scalar = {scalar:#x}, expected = {expected:?}, actual = {actual:?}");
            proptest::prop_assert_eq!(actual, expected);
        }
    }

    proptest::proptest! {
        /// The fast square root must agree with the reference square root, up to the sign.
        #[test]
        fn felt252_sqrt_matches_reference(bytes in proptest::prelude::any::<[u8; 32]>(), square in proptest::prelude::any::<bool>()) {
            let value = Felt::from_bytes_le(&bytes);
            let value = if square { value * value } else { value };

            let expected = value.sqrt().map(|y| y.min(-y));
            let actual = felt252_sqrt(&value).map(|y| y.min(-y));
            println!("value = {value:#x}, expected = {expected:?}, actual = {actual:?}");
            proptest::prop_assert_eq!(actual, expected);
        }
    }

    #[test]
    fn felt252_sqrt_edge_cases() {
        assert_eq!(felt252_sqrt(&Felt::ZERO), Some(Felt::ZERO));
        assert_eq!(felt252_sqrt(&Felt::THREE), None);
        for value in [Felt::ONE, Felt::from(4), Felt::MAX, Felt::MAX * Felt::MAX] {
            let expected = value.sqrt().map(|y| y.min(-y));
            let actual = felt252_sqrt(&value).map(|y| y.min(-y));
            println!("value = {value:#x}, expected = {expected:?}, actual = {actual:?}");
            assert_eq!(actual, expected);
        }
    }

    use super::*;
    use std::{
        env, fs,
        io::{Read, Seek},
        os::fd::AsRawFd,
    };

    /// The 2-CIOS `cairo_native__felt252_mul` must equal the canonical field
    /// product for every input, including 0, 1, -1, and `PRIME`-adjacent values.
    #[test]
    fn felt252_mul_matches_field_product() {
        let cases = [
            Felt::ZERO,
            Felt::ONE,
            Felt::THREE,
            Felt::from(-1),
            Felt::from(-2),
            Felt::from(1234567890123456789u64),
            Felt::from_hex_unchecked(
                "0x4d6e41de886ac83938da3456ccf1481182687989ead34d9d35236f0864575a0",
            ),
            Felt::MAX,
        ];
        for &a in &cases {
            for &b in &cases {
                let mut dst = [0u8; 32];
                cairo_native__felt252_mul(&mut dst, &a.to_bytes_le(), &b.to_bytes_le());
                assert_eq!(
                    Felt::from_bytes_le(&dst),
                    a * b,
                    "felt252_mul({a:#x}, {b:#x}) gave the wrong product"
                );
            }
        }
    }

    /// The raw-representation `cairo_native__felt252_div` must equal the
    /// canonical field quotient for every nonzero divisor.
    #[test]
    fn felt252_div_matches_field_quotient() {
        let cases = [
            Felt::ZERO,
            Felt::ONE,
            Felt::THREE,
            Felt::from(-1),
            Felt::from(-2),
            Felt::from(1234567890123456789u64),
            Felt::from_hex_unchecked(
                "0x4d6e41de886ac83938da3456ccf1481182687989ead34d9d35236f0864575a0",
            ),
            Felt::MAX,
        ];
        for &a in &cases {
            for &b in &cases {
                if b == Felt::ZERO {
                    continue;
                }
                let mut dst = [0u8; 32];
                cairo_native__felt252_div(&mut dst, &a.to_bytes_le(), &b.to_bytes_le());
                assert_eq!(
                    Felt::from_bytes_le(&dst),
                    a.field_div(&NonZeroFelt::from_felt_unchecked(b)),
                    "felt252_div({a:#x}, {b:#x}) gave the wrong quotient"
                );
            }
        }
    }

    pub fn felt252_short_str(value: &str) -> Felt {
        let values: Vec<_> = value
            .chars()
            .filter_map(|c| c.is_ascii().then_some(c as u8))
            .collect();

        assert!(values.len() < 32);
        Felt::from_bytes_be_slice(&values)
    }

    #[test]
    fn test_debug_print() {
        let dir = env::temp_dir();
        fs::remove_file(dir.join("print.txt")).ok();
        let mut file = File::create_new(dir.join("print.txt")).unwrap();
        {
            let fd = file.as_raw_fd();
            let data = felt252_short_str("hello world");
            let data = data.to_bytes_le();
            unsafe { cairo_native__libfunc__debug__print(fd, &data, 1) };
        }
        file.seek(std::io::SeekFrom::Start(0)).unwrap();

        let mut result = String::new();
        file.read_to_string(&mut result).unwrap();

        assert_eq!(
            result,
            "[DEBUG]\t0x68656c6c6f20776f726c64 ('hello world')\n"
        );
    }

    #[test]
    fn test_pederesen() {
        let mut dst = [0; 32];
        let lhs = Felt::from(1).to_bytes_le();
        let rhs = Felt::from(3).to_bytes_le();

        unsafe {
            cairo_native__libfunc__pedersen(&mut dst, &lhs, &rhs);
        }

        assert_eq!(
            dst,
            [
                84, 98, 174, 134, 3, 124, 237, 179, 166, 110, 159, 98, 170, 35, 83, 237, 130, 154,
                236, 0, 205, 134, 200, 185, 39, 92, 0, 228, 132, 217, 130, 5
            ]
        )
    }

    #[test]
    fn test_hades_permutation() {
        let mut op0 = Felt::from(1).to_bytes_le();
        let mut op1 = Felt::from(1).to_bytes_le();
        let mut op2 = Felt::from(1).to_bytes_le();

        unsafe {
            cairo_native__libfunc__hades_permutation(&mut op0, &mut op1, &mut op2);
        }

        assert_eq!(
            Felt::from_bytes_le(&op0),
            Felt::from_hex("0x4ebdde1149fcacbb41e4fc342432a48c97994fd045f432ad234ae9279269779")
                .unwrap()
        );
        assert_eq!(
            Felt::from_bytes_le(&op1),
            Felt::from_hex("0x7f4cec57dd08b69414f7de7dffa230fc90fa3993673c422408af05831e0cc98")
                .unwrap()
        );
        assert_eq!(
            Felt::from_bytes_le(&op2),
            Felt::from_hex("0x5b5d00fd09caade43caffe70527fa84d5d9cd51e22c2ce115693ecbb5854d6a")
                .unwrap()
        );
    }

    #[test]
    fn test_dict() {
        let dict =
            unsafe { cairo_native__dict_new(size_of::<u64>() as u64, align_of::<u64>() as u64) };

        let key = Felt::ONE.to_bytes_le();
        let mut ptr = ptr::null_mut::<u64>();

        assert_eq!(
            unsafe { cairo_native__dict_get(dict, &key, (&raw mut ptr).cast()) },
            0,
        );
        assert!(!ptr.is_null());
        unsafe { *ptr = 24 };

        assert_eq!(
            unsafe { cairo_native__dict_get(dict, &key, (&raw mut ptr).cast()) },
            1,
        );
        assert!(!ptr.is_null());
        assert_eq!(unsafe { *ptr }, 24);
        unsafe { *ptr = 42 };

        let mut range_check = 0;
        let mut gas = 0;

        unsafe { cairo_native__dict_squash(dict, &mut range_check, &mut gas) };
        assert_eq!(gas, 4050);

        // Dict dup/drop are noops with arena allocation.
        // Just verify the dict is still accessible after squash.
        assert_eq!(
            unsafe { cairo_native__dict_get(dict, &key, (&raw mut ptr).cast()) },
            1,
        );
        assert!(!ptr.is_null());
        assert_eq!(unsafe { *ptr }, 42);
    }

    #[test]
    fn test_ec__ec_point() {
        let mut point = [Felt::ZERO.to_bytes_le(), Felt::ZERO.to_bytes_le()];
        let result = unsafe { cairo_native__libfunc__ec__ec_point_try_new_nz(&mut point) };
        // The inifinity point isn't valid.
        assert!(!result);
        let point = AffinePoint::generator();
        let mut point = [point.x().to_bytes_le(), point.y().to_bytes_le()];
        let result = unsafe { cairo_native__libfunc__ec__ec_point_try_new_nz(&mut point) };
        assert!(result);
    }

    /// The native `EcState` encoding of the identity: the canonical `[0, 1, 0]`
    /// emitted by `ec_state_init`.
    fn ec_state_identity() -> [[u8; 32]; EC_STATE_NUM_FELTS] {
        [
            Felt::ZERO.to_bytes_le(),
            Felt::ONE.to_bytes_le(),
            Felt::ZERO.to_bytes_le(),
        ]
    }

    /// The native `EcState` encoding of an affine point, i.e. `[x, y, 1]`.
    fn ec_state_of(x: Felt, y: Felt) -> [[u8; 32]; EC_STATE_NUM_FELTS] {
        [x.to_bytes_le(), y.to_bytes_le(), Felt::ONE.to_bytes_le()]
    }

    /// Normalise a projective state so it can be compared against an affine
    /// point; `None` is the point at infinity. Representatives are not unique, so
    /// tests must compare through here rather than on the raw bytes.
    fn ec_state_to_affine(state: &[[u8; 32]; EC_STATE_NUM_FELTS]) -> Option<(Felt, Felt)> {
        ec_read_state(state)
            .to_affine()
            .ok()
            .map(|point| (point.x(), point.y()))
    }

    #[test]
    fn test_ec__ec_state_add__from_zero() {
        let g = AffinePoint::generator();
        let mut state = ec_state_identity();
        let point = [g.x().to_bytes_le(), g.y().to_bytes_le()];
        unsafe { cairo_native__libfunc__ec__ec_state_add(&mut state, &point) };
        assert_eq!(ec_state_to_affine(&state), Some((g.x(), g.y())));
    }

    #[test]
    fn test_ec__ec_state_add__to_zero() {
        let g = AffinePoint::generator();
        let mut state = ec_state_of(g.x(), g.y());
        let point = [g.x().to_bytes_le(), (-g.y()).to_bytes_le()];
        unsafe { cairo_native__libfunc__ec__ec_state_add(&mut state, &point) };
        // `G + (-G)` is the point at infinity, which is `Z == 0` — *not* an
        // all-zero byte pattern, since `X` and `Y` are left arbitrary.
        assert_eq!(Felt::from_bytes_le(&state[2]), Felt::ZERO);
        assert_eq!(ec_state_to_affine(&state), None);
    }

    /// A state that has reached infinity is the group identity, so adding a
    /// further point must yield exactly that point.
    #[test]
    fn test_ec__ec_state_add__through_zero() {
        let g = AffinePoint::generator();
        let r = AffinePoint::new(
            Felt::from(1234),
            Felt::from_dec_str(
                "1301976514684871091717790968549291947487646995000837413367950573852273027507",
            )
            .unwrap(),
        )
        .unwrap();

        let mut state = ec_state_of(g.x(), g.y());
        unsafe {
            cairo_native__libfunc__ec__ec_state_add(
                &mut state,
                &[g.x().to_bytes_le(), (-g.y()).to_bytes_le()],
            );
            cairo_native__libfunc__ec__ec_state_add(
                &mut state,
                &[r.x().to_bytes_le(), r.y().to_bytes_le()],
            );
        };
        assert_eq!(ec_state_to_affine(&state), Some((r.x(), r.y())));
    }

    /// Two distinct points sharing a `y` coordinate are an ordinary addition, not
    /// a degenerate case. Regression test for lambdaworks' `operate_with_affine`,
    /// whose transposed guards collapse them to the point at infinity.
    #[test]
    fn test_ec__ec_state_add__shared_y() {
        let y = Felt::from_hex_unchecked(
            "0x27ff039852193be63e77b8e6adc0b6fbe76e54ff6ad53510fdc370d58446a68",
        );
        let qx = Felt::from_hex_unchecked(
            "0x1bbf97b3eb870eda30823a6f4099695e934127b9a37183c475fa4e64db939d3",
        );

        let mut state = ec_state_of(Felt::ONE, y);
        unsafe {
            cairo_native__libfunc__ec__ec_state_add(
                &mut state,
                &[qx.to_bytes_le(), y.to_bytes_le()],
            )
        };

        // The three `x` roots of a fixed `y` sum to zero, so the sum is the third
        // root with the `y` negated.
        assert_eq!(ec_state_to_affine(&state), Some((-(Felt::ONE + qx), -y)));
    }

    #[test]
    fn test_ec__ec_state_add_mul__from_zero() {
        let g = AffinePoint::generator();
        let mut state = ec_state_identity();
        let scalar = Felt::ONE.to_bytes_le();
        let point = [g.x().to_bytes_le(), g.y().to_bytes_le()];
        unsafe { cairo_native__libfunc__ec__ec_state_add_mul(&mut state, &scalar, &point) };
        assert_eq!(ec_state_to_affine(&state), Some((g.x(), g.y())));
    }

    #[test]
    fn test_ec__ec_state_add_mul__to_zero() {
        // (-G) + 1*G = identity
        let g = AffinePoint::generator();
        let mut state = ec_state_of(g.x(), -g.y());
        let scalar = Felt::ONE.to_bytes_le();
        let point = [g.x().to_bytes_le(), g.y().to_bytes_le()];
        unsafe { cairo_native__libfunc__ec__ec_state_add_mul(&mut state, &scalar, &point) };
        assert_eq!(Felt::from_bytes_le(&state[2]), Felt::ZERO);
        assert_eq!(ec_state_to_affine(&state), None);
    }

    #[test]
    fn test_ec__ec_state_finalize__zero() {
        let state = ec_state_identity();
        let mut point = [[0u8; 32]; EC_POINT_NUM_FELTS];
        let result =
            unsafe { cairo_native__libfunc__ec__ec_state_try_finalize_nz(&mut point, &state) };
        assert!(!result);
        // The caller loads `point` unconditionally, so it must be defined.
        assert_eq!(point, [[0u8; 32]; EC_POINT_NUM_FELTS]);
    }

    #[test]
    fn test_ec__ec_state_finalize__non_zero() {
        let g = AffinePoint::generator();
        let state = ec_state_of(g.x(), g.y());
        let mut point = [[0u8; 32]; EC_POINT_NUM_FELTS];
        let result =
            unsafe { cairo_native__libfunc__ec__ec_state_try_finalize_nz(&mut point, &state) };
        assert!(result);
        assert_eq!(point[0], g.x().to_bytes_le());
        assert_eq!(point[1], g.y().to_bytes_le());
    }

    /// `finalize` must normalise, not just copy: a non-canonical representative
    /// `[2x, 2y, 2]` denotes the same affine point as `[x, y, 1]`.
    #[test]
    fn test_ec__ec_state_finalize__non_canonical() {
        let g = AffinePoint::generator();
        let state = [
            (g.x() * Felt::TWO).to_bytes_le(),
            (g.y() * Felt::TWO).to_bytes_le(),
            Felt::TWO.to_bytes_le(),
        ];
        let mut point = [[0u8; 32]; EC_POINT_NUM_FELTS];
        let result =
            unsafe { cairo_native__libfunc__ec__ec_state_try_finalize_nz(&mut point, &state) };
        assert!(result);
        assert_eq!(point[0], g.x().to_bytes_le());
        assert_eq!(point[1], g.y().to_bytes_le());
    }

    #[test]
    fn test_ec__ec_point_add() {
        // Test values taken from starknet-rs
        let x = Felt::from_dec_str(
            "874739451078007766457464989774322083649278607533249481151382481072868806602",
        )
        .unwrap();
        let y = Felt::from_dec_str(
            "152666792071518830868575557812948353041420400780739481342941381225525861407",
        )
        .unwrap();

        let mut state = ec_state_of(x, y);
        let point = [x.to_bytes_le(), y.to_bytes_le()];

        unsafe {
            cairo_native__libfunc__ec__ec_state_add(&mut state, &point);
        };

        assert_eq!(
            ec_state_to_affine(&state),
            Some((
                Felt::from_dec_str(
                    "3324833730090626974525872402899302150520188025637965566623476530814354734325",
                )
                .unwrap(),
                Felt::from_dec_str(
                    "3147007486456030910661996439995670279305852583596209647900952752170983517249",
                )
                .unwrap()
            ))
        );
    }
}
