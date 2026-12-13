//! Briefing: a paced browser briefing surface for coding agents, exposed as a CLI,
//! an MCP server (stdio or streamable HTTP), and a shared hub.

pub mod assets;
pub mod attachments;
pub mod auth;
pub mod auth_http;
pub mod backend;
pub mod bind;
pub mod browser;
pub mod content;
pub mod guidance;
pub mod http;
pub mod hub;
pub mod local_hub;
pub mod mcp;
pub mod migrate;
pub mod protocol;
pub mod response;
pub mod store;
pub mod tailscale;
pub mod tls;

pub use backend::{Backend, BackendKind, Created, RemoteBackend, Site};
pub use bind::{BindMode, BindTarget, Scope};
pub use content::Briefing;
pub use hub::{BriefingStatus, Hub, HubConfig};
pub use response::{BriefingOutcome, BriefingResponse, Outcome};
