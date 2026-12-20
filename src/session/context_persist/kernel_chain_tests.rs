use super::*;

fn admission_effect(bytes: u64) -> crate::context_kernel::events::EventKind {
    crate::context_kernel::events::EventKind::OperationCommit {
        class: crate::context_kernel::events::OperationClass::AdmitIngress,
        subject: crate::context_txn::executor::SESSION_SCOPE,
        argument: bytes,
    }
}

fn admission_budget() -> crate::context_txn::budget::Budget {
    crate::context_txn::budget::Budget {
        b: ADMISSION_REGION_BUDGET,
        r: ADMISSION_RECLAMATION_RESERVE,
        h: ADMISSION_HEADROOM,
    }
}

/// One admission through the production sequencing path: the same
/// `sequence_admission` seam `ingest_bulk_committed` drives.
fn admit(state: &mut ContextState, bytes: u64) {
    let parent_version = state.store.index().len() as u64;
    let bound = bytes + crate::context_txn::budget::Margins::V1.commit_frame;
    sequence_admission(
        state,
        parent_version,
        bound,
        bytes,
        Some(admission_effect(bytes)),
        &admission_budget(),
        bytes,
    )
    .expect("the admission commits");
}

/// GREEN (132): the production admission path records the kernel chain it
/// reaches, and a process that reopens the recorded chain - what recovery
/// hands a restarted session - continues it instead of re-minting used
/// sequence numbers from genesis.
#[test]
fn recovery_resumes_recorded_sequence_in_production_path() {
    let mut first = new_context_state([0u8; 32].into());
    assert_eq!(
        first.kernel_chain.0,
        crate::context_kernel::events::FIRST_SEQUENCE,
        "a fresh session starts at genesis"
    );
    admit(&mut first, 8);
    let (next, checksum) = first.kernel_chain;
    assert!(
        next > crate::context_kernel::events::FIRST_SEQUENCE,
        "the first admission advanced the recorded chain"
    );
    assert_ne!(
        checksum,
        crate::context_kernel::events::GENESIS_CHECKSUM,
        "the recorded chain commits to the appended events"
    );

    // Recovery: the next process reopens the recorded chain (issue 132).
    let mut recovered = new_context_state([0u8; 32].into());
    recovered.kernel_chain = (next, checksum);
    admit(&mut recovered, 8);
    assert!(
        recovered.kernel_chain.0 > next,
        "the recovered process continues the recorded chain"
    );
    assert_ne!(
        recovered.kernel_chain.1, checksum,
        "the recovered process chains onto the recorded head"
    );
}
