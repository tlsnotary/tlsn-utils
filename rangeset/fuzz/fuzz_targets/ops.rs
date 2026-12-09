#![no_main]

//! Single operator-matrix fuzz target.
//!
//! The set operators are generic over `IntoRangeIterator`, which means the same
//! operation reaches *different* concrete iterator implementations depending on
//! whether each operand is owned (`IntoRangeIter`, slices into a `Vec`) or
//! borrowed (`RangeIter`, a remaining-slice iterator), and whether it is a
//! `RangeSet` or a `Range` (`Once`). Those implementations have separate
//! `seek_end_ge` code, so an operation that is correct for one ownership/shape
//! can hang or be wrong for another (e.g. the owned `|` regression).
//!
//! Rather than one target per operation, this exercises the whole matrix:
//!   op in {union, difference, intersection, symmetric_difference}
//!   shape in {set/set, set/range, range/set, range/range}
//!   ownership in {owned/owned, owned/borrowed, borrowed/owned, borrowed/borrowed}
//! plus the in-place `op=` / `*_mut` forms and the `Range op RangeSet`
//! operator impls, checking every result against an independent value-set
//! oracle and the representation invariants.

use core::ops::Range;
use std::collections::HashSet;

use libfuzzer_sys::fuzz_target;

use rangeset::iter::IntoRangeIterator;
use rangeset::prelude::*;
use rangeset::set::RangeSet;
use rangeset_fuzz::{SmallSet, assert_invariants};

fn values<I: IntoRangeIterator<u8>>(iter: I) -> HashSet<u8> {
    iter.into_range_iter().flatten().collect()
}

fn check(out: RangeSet<u8>, expected: &HashSet<u8>, ctx: &str) {
    assert_eq!(&values(&out), expected, "{ctx}");
    assert_invariants(out);
}

fn union<A, B>(a: A, b: B) -> RangeSet<u8>
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().union(b).into_set()
}

fn difference<A, B>(a: A, b: B) -> RangeSet<u8>
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().difference(b).into_set()
}

fn intersection<A, B>(a: A, b: B) -> RangeSet<u8>
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().intersection(b).into_set()
}

fn symmetric_difference<A, B>(a: A, b: B) -> RangeSet<u8>
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().symmetric_difference(b).into_set()
}

fn union_mut<B: IntoRangeIterator<u8>>(mut a: RangeSet<u8>, b: B) -> RangeSet<u8> {
    a.union_mut(b);
    a
}

fn difference_mut<B: IntoRangeIterator<u8>>(mut a: RangeSet<u8>, b: B) -> RangeSet<u8> {
    a.difference_mut(b);
    a
}

fn intersection_mut<B: IntoRangeIterator<u8>>(mut a: RangeSet<u8>, b: B) -> RangeSet<u8> {
    a.intersection_mut(b);
    a
}

fn symmetric_difference_mut<B: IntoRangeIterator<u8>>(mut a: RangeSet<u8>, b: B) -> RangeSet<u8> {
    a.symmetric_difference_mut(b);
    a
}

fn is_subset<A, B>(a: A, b: B) -> bool
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().is_subset(b)
}

fn is_superset<A, B>(a: A, b: B) -> bool
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().is_superset(b)
}

fn is_disjoint<A, B>(a: A, b: B) -> bool
where
    A: IntoRangeIterator<u8>,
    B: IntoRangeIterator<u8>,
{
    a.into_range_iter().is_disjoint(b)
}

// The four owned/borrowed combinations for one left/right operand pair.
macro_rules! matrix {
    ($op:ident, $lhs:expr, $rhs:expr, $expected:expr, $ctx:literal) => {{
        let expected = $expected;
        check(
            $op(($lhs).clone(), ($rhs).clone()),
            &expected,
            concat!($ctx, " [owned/owned]"),
        );
        check(
            $op(($lhs).clone(), &($rhs)),
            &expected,
            concat!($ctx, " [owned/borrowed]"),
        );
        check(
            $op(&($lhs), ($rhs).clone()),
            &expected,
            concat!($ctx, " [borrowed/owned]"),
        );
        check(
            $op(&($lhs), &($rhs)),
            &expected,
            concat!($ctx, " [borrowed/borrowed]"),
        );
    }};
}

// In-place `*_mut` forms with an owned and a borrowed RHS.
macro_rules! assign_matrix {
    ($op:ident, $lhs:expr, $rhs:expr, $expected:expr, $ctx:literal) => {{
        let expected = $expected;
        check(
            $op(($lhs).clone(), ($rhs).clone()),
            &expected,
            concat!($ctx, " [mut owned]"),
        );
        check(
            $op(($lhs).clone(), &($rhs)),
            &expected,
            concat!($ctx, " [mut borrowed]"),
        );
    }};
}

// `Range op RangeSet` operator impls with owned and borrowed RHS.
macro_rules! range_lhs_matrix {
    ($op:tt, $lhs:expr, $rhs:expr, $expected:expr, $ctx:literal) => {{
        let expected = $expected;
        check((($lhs).clone() $op ($rhs).clone()).into_set(), &expected, concat!($ctx, " [range lhs, owned rhs]"));
        check((($lhs).clone() $op &($rhs)).into_set(), &expected, concat!($ctx, " [range lhs, borrowed rhs]"));
    }};
}

// The four owned/borrowed combinations for a predicate.
macro_rules! predicate_matrix {
    ($pred:ident, $lhs:expr, $rhs:expr, $expected:expr, $ctx:literal) => {{
        let expected: bool = $expected;
        assert_eq!(
            $pred(($lhs).clone(), ($rhs).clone()),
            expected,
            concat!($ctx, " [owned/owned]")
        );
        assert_eq!(
            $pred(($lhs).clone(), &($rhs)),
            expected,
            concat!($ctx, " [owned/borrowed]")
        );
        assert_eq!(
            $pred(&($lhs), ($rhs).clone()),
            expected,
            concat!($ctx, " [borrowed/owned]")
        );
        assert_eq!(
            $pred(&($lhs), &($rhs)),
            expected,
            concat!($ctx, " [borrowed/borrowed]")
        );
    }};
}

fuzz_target!(|r: (SmallSet, SmallSet, Range<u8>, Range<u8>)| {
    let s1: RangeSet<u8> = r.0.into();
    let s2: RangeSet<u8> = r.1.into();
    let r1 = r.2;
    let r2 = r.3;

    let vs1 = values(&s1);
    let vs2 = values(&s2);
    let vr1 = values(r1.clone());
    let vr2 = values(r2.clone());

    // set/set
    matrix!(union, s1, s2, &vs1 | &vs2, "union set/set");
    matrix!(difference, s1, s2, &vs1 - &vs2, "difference set/set");
    matrix!(intersection, s1, s2, &vs1 & &vs2, "intersection set/set");
    matrix!(symmetric_difference, s1, s2, &vs1 ^ &vs2, "symdiff set/set");

    // set/range
    matrix!(union, s1, r1, &vs1 | &vr1, "union set/range");
    matrix!(difference, s1, r1, &vs1 - &vr1, "difference set/range");
    matrix!(intersection, s1, r1, &vs1 & &vr1, "intersection set/range");
    matrix!(
        symmetric_difference,
        s1,
        r1,
        &vs1 ^ &vr1,
        "symdiff set/range"
    );

    // range/set
    matrix!(union, r1, s1, &vr1 | &vs1, "union range/set");
    matrix!(difference, r1, s1, &vr1 - &vs1, "difference range/set");
    matrix!(intersection, r1, s1, &vr1 & &vs1, "intersection range/set");
    matrix!(
        symmetric_difference,
        r1,
        s1,
        &vr1 ^ &vs1,
        "symdiff range/set"
    );

    // range/range
    matrix!(union, r1, r2, &vr1 | &vr2, "union range/range");
    matrix!(difference, r1, r2, &vr1 - &vr2, "difference range/range");
    matrix!(
        intersection,
        r1,
        r2,
        &vr1 & &vr2,
        "intersection range/range"
    );
    matrix!(
        symmetric_difference,
        r1,
        r2,
        &vr1 ^ &vr2,
        "symdiff range/range"
    );

    // predicates (also `seek_end_ge`-based, so they share the ownership
    // variance and can rewind on the owned iterator too)
    predicate_matrix!(is_subset, s1, s2, vs1.is_subset(&vs2), "subset set/set");
    predicate_matrix!(
        is_superset,
        s1,
        s2,
        vs1.is_superset(&vs2),
        "superset set/set"
    );
    predicate_matrix!(
        is_disjoint,
        s1,
        s2,
        vs1.is_disjoint(&vs2),
        "disjoint set/set"
    );

    predicate_matrix!(is_subset, s1, r1, vs1.is_subset(&vr1), "subset set/range");
    predicate_matrix!(
        is_superset,
        s1,
        r1,
        vs1.is_superset(&vr1),
        "superset set/range"
    );
    predicate_matrix!(
        is_disjoint,
        s1,
        r1,
        vs1.is_disjoint(&vr1),
        "disjoint set/range"
    );

    predicate_matrix!(is_subset, r1, s1, vr1.is_subset(&vs1), "subset range/set");
    predicate_matrix!(
        is_superset,
        r1,
        s1,
        vr1.is_superset(&vs1),
        "superset range/set"
    );
    predicate_matrix!(
        is_disjoint,
        r1,
        s1,
        vr1.is_disjoint(&vs1),
        "disjoint range/set"
    );

    predicate_matrix!(is_subset, r1, r2, vr1.is_subset(&vr2), "subset range/range");
    predicate_matrix!(
        is_superset,
        r1,
        r2,
        vr1.is_superset(&vr2),
        "superset range/range"
    );
    predicate_matrix!(
        is_disjoint,
        r1,
        r2,
        vr1.is_disjoint(&vr2),
        "disjoint range/range"
    );

    // set <- set / set <- range, in place
    assign_matrix!(union_mut, s1, s2, &vs1 | &vs2, "union_mut set/set");
    assign_matrix!(
        difference_mut,
        s1,
        s2,
        &vs1 - &vs2,
        "difference_mut set/set"
    );
    assign_matrix!(
        intersection_mut,
        s1,
        s2,
        &vs1 & &vs2,
        "intersection_mut set/set"
    );
    assign_matrix!(
        symmetric_difference_mut,
        s1,
        s2,
        &vs1 ^ &vs2,
        "symdiff_mut set/set"
    );
    assign_matrix!(union_mut, s1, r1, &vs1 | &vr1, "union_mut set/range");
    assign_matrix!(
        difference_mut,
        s1,
        r1,
        &vs1 - &vr1,
        "difference_mut set/range"
    );
    assign_matrix!(
        intersection_mut,
        s1,
        r1,
        &vs1 & &vr1,
        "intersection_mut set/range"
    );
    assign_matrix!(
        symmetric_difference_mut,
        s1,
        r1,
        &vs1 ^ &vr1,
        "symdiff_mut set/range"
    );

    // `Range op RangeSet` operator impls (owned / borrowed RHS)
    range_lhs_matrix!(|, r1, s1, &vr1 | &vs1, "or range/set");
    range_lhs_matrix!(-, r1, s1, &vr1 - &vs1, "sub range/set");
    range_lhs_matrix!(&, r1, s1, &vr1 & &vs1, "and range/set");
    range_lhs_matrix!(^, r1, s1, &vr1 ^ &vs1, "xor range/set");
});
