use crate::SolverException;
use dp_tables::{BuildError, Refusal, memory::OutOfMemory};

#[derive(Debug)]
pub(in crate::tropical) enum NoAnswer {
    /// Contour can still solve the craft.
    GaveUp(Reason),
    Failed(SolverException),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tropical) enum Reason {
    MaxQualityOutOfReach,
    NoBound,
    SearchStalled,
    OutOfMemory,
    TooManyLabels,
    NoLengthLeft,
}

impl From<Reason> for NoAnswer {
    fn from(reason: Reason) -> Self {
        Self::GaveUp(reason)
    }
}

impl From<OutOfMemory> for NoAnswer {
    fn from(_: OutOfMemory) -> Self {
        Self::GaveUp(Reason::OutOfMemory)
    }
}

impl From<SolverException> for NoAnswer {
    fn from(error: SolverException) -> Self {
        match error {
            SolverException::OutOfMemory => Self::GaveUp(Reason::OutOfMemory),
            SolverException::SearchQueueCapacityExceeded => Self::GaveUp(Reason::TooManyLabels),
            SolverException::NoSolution
            | SolverException::Interrupted
            | SolverException::UnsupportedSettings(_)
            | SolverException::InternalError(_) => Self::Failed(error),
        }
    }
}

impl From<BuildError> for NoAnswer {
    fn from(error: BuildError) -> Self {
        match error {
            BuildError::Interrupted => Self::Failed(SolverException::Interrupted),
            BuildError::Refused(Refusal::OutOfMemory) => Self::GaveUp(Reason::OutOfMemory),
            BuildError::Refused(_) | BuildError::NoWalk(_) => Self::GaveUp(Reason::NoBound),
        }
    }
}
