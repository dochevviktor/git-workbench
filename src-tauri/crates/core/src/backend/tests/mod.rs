//! The session core's tests: one case per case of the original suites, and the concurrency cases
//! that a multi-threaded runtime makes necessary.

mod concurrency;
mod lifecycle;
mod limits;
mod manager;
mod recovery;
mod routing;
mod seam;
mod sessions;
mod support;
mod trust_and_queue;
mod workspaces;
