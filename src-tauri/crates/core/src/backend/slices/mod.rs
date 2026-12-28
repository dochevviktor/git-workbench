//! The feature slices of the facade.
//!
//! The session core ([`crate::backend`]) owns sessions, trust, the mutation queue, operations and
//! the lifecycle. Everything a repository can *do* is a slice: one file per slice, each with one
//! `register` function that adds its request channels to the router and keeps its own state in
//! the backend through [`Backend::extension`]. Every slice is part of the build and is registered
//! right after the session core's own channels; together with the session core they answer every
//! contract channel that is not the shell's.
//!
//! A slice touches the backend only through its public API; nothing in this directory needs a
//! change to the session core. The compiler would let a slice reach further, because this
//! directory is inside the backend's module: the fields of [`Backend`] and everything marked
//! `pub(super)` belong to the session core and its locking rules, and are not for slices.

use std::sync::Arc;

use crate::backend::Backend;
use crate::ipc::Router;

mod e1;
mod e2;
mod e3;
mod e4;
mod e5;
mod e6;
mod e7;
mod e8;

/// Registers the channels of every slice.
pub(super) fn register(router: &mut Router, backend: &Arc<Backend>) {
    e1::register(router, backend);
    e2::register(router, backend);
    e3::register(router, backend);
    e4::register(router, backend);
    e5::register(router, backend);
    e6::register(router, backend);
    e7::register(router, backend);
    e8::register(router, backend);
}
