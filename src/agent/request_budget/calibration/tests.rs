use super::*;

fn contract(tag: &str) -> String {
    tag.repeat(64)
}

fn pair(contract_hash: &str, estimated_input: u64, observed_input: u64) -> Observation {
    Observation {
        contract_hash: contract_hash.into(),
        estimated_input,
        observed_input,
    }
}

// Corpus pinned in source before execution: neutral estimates and the provider counts
// observed for them. The training residuals are 3, 7 and 5; the held-out residuals are
// 6, 7 and 4. Provider observations here are synthetic only.
const TRAIN: [(u64, u64); 3] = [(100, 103), (250, 257), (40, 45)];
const HELD_OUT: [(u64, u64); 3] = [(300, 306), (80, 87), (500, 504)];

#[test]
fn pinned_corpus_has_zero_underbounds_and_a_typed_failure_past_the_margin() {
    let contract = contract("a");
    let train: Vec<_> = TRAIN
        .iter()
        .map(|&(estimate, observed)| pair(&contract, estimate, observed))
        .collect();
    assert_eq!(margin(&contract, &train), Some(7));
    for (estimate, observed) in HELD_OUT {
        let bound = Bound::new(estimate, margin(&contract, &train));
        assert_eq!(bound.bounded_input, Some(estimate + 7));
        assert_eq!(check_held_out(&bound, Some(observed)), Ok(()));
        assert_eq!(
            check_held_out(&bound, Some(estimate + 7 + 1)),
            Err(CalibrationError::Underbound)
        );
        assert_eq!(bound.miss_tokens(estimate + 7 + 3), Some(3));
    }
}

#[test]
fn the_margin_only_grows_and_ignores_other_contracts() {
    let (a, b) = (contract("a"), contract("b"));
    assert_eq!(margin(&a, &[]), None);
    let mut observations = vec![pair(&a, 100, 130), pair(&b, 100, 5_000)];
    assert_eq!(margin(&a, &observations), Some(30));
    // A smaller residual, or an observation below its estimate, keeps the maximum.
    observations.push(pair(&a, 100, 110));
    observations.push(pair(&a, 100, 40));
    assert_eq!(margin(&a, &observations), Some(30));
    observations.push(pair(&a, 100, 150));
    assert_eq!(margin(&a, &observations), Some(50));
    assert_eq!(margin(&b, &observations), Some(4_900));
    assert_eq!(margin(&contract("c"), &observations), None);
}

#[test]
fn an_observation_below_its_estimate_establishes_a_zero_margin() {
    let a = contract("a");
    assert_eq!(margin(&a, &[pair(&a, 100, 10)]), Some(0));
}

#[test]
fn uncalibrated_bounds_have_no_miss_and_calibrated_ones_report_it() {
    let bound = Bound::new(100, None);
    assert_eq!(bound.bounded_input, Some(100));
    assert_eq!(bound.miss_tokens(10_000), None);
    assert_eq!(
        check_held_out(&bound, Some(100)),
        Ok(()),
        "an uncalibrated bound has nothing to miss"
    );
    let bound = Bound::new(100, Some(20));
    assert_eq!(bound.miss_tokens(120), None);
    assert_eq!(bound.miss_tokens(121), Some(1));
    assert_eq!(
        check_held_out(&bound, None),
        Err(CalibrationError::Unavailable)
    );
}

#[test]
fn reserves_count_toward_the_limit_and_overflow_is_a_refusal_not_a_wrap() {
    let bound = Bound::new(900, Some(50));
    assert!(!bound.exceeds(1_000, 50, 0));
    assert!(bound.exceeds(1_000, 51, 0));
    assert!(bound.exceeds(1_000, 50, 1));
    let overflowing = Bound::new(u64::MAX, Some(1));
    assert_eq!(overflowing.bounded_input, None);
    assert!(overflowing.exceeds(u64::MAX, 0, 0));
    assert_eq!(
        check_held_out(&overflowing, Some(1)),
        Err(CalibrationError::Unavailable)
    );
    let huge = Bound::new(10, Some(5));
    assert!(huge.exceeds(u64::MAX, u64::MAX, 0));
}
