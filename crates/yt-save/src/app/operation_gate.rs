//! Admission tracking for work that must finish before a power action.
//!
//! Admit work before spawning it and keep the guard through all child work and
//! durable writes. A power commitment freezes new admissions while the caller
//! checks durable queue state and initiates the OS action.
use std::sync::{Arc, Mutex, TryLockError, Weak};

#[derive(Default)]
struct State {
    active: usize,
    generation: u64,
    power_committed: bool,
}

#[derive(Clone, Default)]
pub struct OperationGate {
    state: Arc<Mutex<State>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionError {
    Busy,
    PowerCommitted,
    Unavailable,
}

/// An idle observation becomes invalid if any work starts, even if it ends
/// again before the countdown expires.
#[derive(Clone)]
pub struct IdleGeneration {
    state: Weak<Mutex<State>>,
    generation: u64,
}

pub struct Snapshot {
    pub active: usize,
    pub power_committed: bool,
    pub idle_generation: Option<IdleGeneration>,
}

#[must_use = "keep the operation guard until the work and its writes finish"]
pub struct OperationGuard {
    gate: OperationGate,
}

#[must_use = "hold the power commitment until the OS request finishes or is canceled"]
pub struct PowerCommitment {
    gate: OperationGate,
}

impl OperationGate {
    /// Nonblocking. Call before starting or spawning work. Busy callers may
    /// report the conflict or retry later; they must never start untracked work.
    pub fn try_admit(&self) -> Result<OperationGuard, AdmissionError> {
        let mut state = self.state.try_lock().map_err(lock_error)?;
        if state.power_committed {
            return Err(AdmissionError::PowerCommitted);
        }
        let active = state.active.checked_add(1).ok_or(AdmissionError::Unavailable)?;
        let generation = state.generation.checked_add(1).ok_or(AdmissionError::Unavailable)?;
        state.active = active;
        state.generation = generation;
        Ok(OperationGuard { gate: self.clone() })
    }

    /// Returns None on lock contention or poisoned state. Treat this as busy.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let state = self.state.try_lock().ok()?;
        Some(Snapshot {
            active: state.active,
            power_committed: state.power_committed,
            idle_generation: (state.active == 0 && !state.power_committed)
                .then(|| IdleGeneration {
                    state: Arc::downgrade(&self.state),
                    generation: state.generation,
                }),
        })
    }

    /// Atomically freeze admission if no work has started since the idle
    /// observation. Keep the returned guard while checking the database and
    /// requesting the power action. Dropping it cancels or finishes the freeze.
    pub fn try_commit(&self, idle: IdleGeneration) -> Result<PowerCommitment, AdmissionError> {
        let mut state = self.state.try_lock().map_err(lock_error)?;
        if state.power_committed {
            return Err(AdmissionError::PowerCommitted);
        }
        if !Weak::ptr_eq(&idle.state, &Arc::downgrade(&self.state))
            || state.active != 0 || state.generation != idle.generation {
            return Err(AdmissionError::Busy);
        }
        state.generation = state.generation.checked_add(1).ok_or(AdmissionError::Unavailable)?;
        state.power_committed = true;
        Ok(PowerCommitment { gate: self.clone() })
    }
}

fn lock_error<T>(error: TryLockError<T>) -> AdmissionError {
    match error {
        TryLockError::WouldBlock => AdmissionError::Busy,
        TryLockError::Poisoned(_) => AdmissionError::Unavailable,
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        // A poisoned gate remains unavailable to future admissions.
        if let Ok(mut state) = self.gate.state.lock() {
            state.active -= 1;
        }
    }
}

impl Drop for PowerCommitment {
    fn drop(&mut self) {
        if let Ok(mut state) = self.gate.state.lock() {
            state.power_committed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_work_invalidates_a_countdown() {
        let gate = OperationGate::default();
        let idle = gate.snapshot().unwrap().idle_generation.unwrap();
        let work = gate.try_admit().unwrap();
        assert!(gate.snapshot().unwrap().idle_generation.is_none());
        assert!(matches!(gate.try_commit(idle.clone()), Err(AdmissionError::Busy)));
        drop(work);
        assert!(matches!(gate.try_commit(idle), Err(AdmissionError::Busy)));
        let new_idle = gate.snapshot().unwrap().idle_generation.unwrap();
        assert!(gate.try_commit(new_idle).is_ok());
    }

    #[test]
    fn commitment_excludes_work_until_canceled_or_finished() {
        let gate = OperationGate::default();
        let idle = gate.snapshot().unwrap().idle_generation.unwrap();
        let commitment = gate.try_commit(idle.clone()).unwrap();
        assert!(matches!(gate.try_admit(), Err(AdmissionError::PowerCommitted)));
        assert!(matches!(gate.try_commit(idle.clone()), Err(AdmissionError::PowerCommitted)));
        drop(commitment);
        assert!(matches!(gate.try_commit(idle), Err(AdmissionError::Busy)));
        assert!(gate.try_admit().is_ok());
    }

    #[test]
    fn idle_generation_cannot_be_used_with_another_gate() {
        let first = OperationGate::default();
        let second = OperationGate::default();
        let idle = first.snapshot().unwrap().idle_generation.unwrap();
        assert!(matches!(second.try_commit(idle), Err(AdmissionError::Busy)));
    }

    #[test]
    fn contended_admission_fails_without_blocking() {
        let gate = OperationGate::default();
        let _locked = gate.state.lock().unwrap();
        assert!(matches!(gate.try_admit(), Err(AdmissionError::Busy)));
        assert!(gate.snapshot().is_none());
    }
}
