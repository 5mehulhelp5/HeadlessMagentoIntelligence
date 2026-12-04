mod cli_environment;
mod diagnostics;
mod discovery;
mod index;
mod inspect;
mod magerun;

mod project;
mod protocol;
mod skills;

pub use index::{Index, ModuleMatch};
pub use project::Project;
pub use protocol::serve;
