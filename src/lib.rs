//! templateguard — shows what a change to a shared Azure DevOps YAML template does
//! to every pipeline that uses it, before the change is merged.

pub mod ado;
pub mod impact;
pub mod report;
pub mod yaml;
