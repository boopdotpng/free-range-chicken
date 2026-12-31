//! Agent Client Protocol (ACP) stdio JSON-RPC 2.0 client, with Antigravity (`agy acp`) and Claude
//! (`claude-agent-acp`) integrations.
//!
//! Spawns Google's official `agy acp` binary over stdio, reusing the user's existing `agy`
//! sign-in (with `agy acp --login` available when unauthenticated). Keeps transport framing,
//! ACP wire types, and Antigravity-specific policy cleanly separated.
pub mod antigravity;
pub mod claude;
pub mod protocol;
pub mod transport;

pub use antigravity::{
    AntigravityBinary, AntigravityQuotaBucket, AntigravityUsageLimits, DiscoveredModel,
    MIN_OPEN_ACCESS_VERSION, ParsedElicitation, ToolCallSnapshot, extract_diffstat,
    extract_elicitation_form, extract_permission_question, fetch_antigravity_usage,
    find_antigravity_binary, is_forwarded_child_tool_call, is_gemini_model, is_update_steps_call,
    parse_version, run_antigravity_login, version_supports_open_access,
};
pub use protocol::{
    AvailableCommand, ConfigOption, ConfigOptionEntry, ConfigSelectOption, ContentBlock,
    ElicitationCreateParams, ElicitationResponse, InitializeResult, McpServerConfig,
    PermissionOption, PromptResult, PromptUsage, RequestPermissionParams,
    RequestPermissionResponse, SessionNotification, SessionSetupResult, SessionUpdate,
    ToolCallContent, ToolCallLocation,
};
pub use transport::{AcpClient, AcpSpawnConfig, IncomingMessage, ServerRequest};
