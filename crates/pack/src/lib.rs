//! Catalog code shared by the offline packer and the server: the KiCad symbol
//! reader, and the checks that turn a tokito-api generated revision into a
//! served symbol.

#[allow(dead_code)]
mod emit;
mod generated_revision;
#[allow(dead_code)]
mod ingest;
mod kicad;
mod sexpr;

pub use generated_revision::{resolve_generated_revision, GeneratedRevision};
