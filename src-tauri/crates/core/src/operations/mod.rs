//! Long-running work and its lifecycle.

pub mod registry;

pub use registry::{
    OperationDescriptor, OperationHandle, OperationListener, OperationOutcome, OperationRegistry, OperationStart,
    OwnerId, CANCELLED,
};
