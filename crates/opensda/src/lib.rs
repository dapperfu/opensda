//! Flash client for the OpenSDA GDB server, shared by the `opensda` command and
//! the `opensda-gui` window. [`job::run`] does a whole job; install a
//! [`report::Reporter`] to receive its messages and progress.

pub mod elf;
pub mod erase;
pub mod flash;
pub mod ihex;
pub mod job;
pub mod report;
pub mod rsp;
