//! Domain types shared by the database, the runner and the web layer.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protocol {
    Messages,
    Responses,
    Chat,
    GenerateContent,
}

impl Protocol {
    pub const ALL: [Protocol; 4] = [
        Protocol::Messages,
        Protocol::Responses,
        Protocol::Chat,
        Protocol::GenerateContent,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Messages => "messages",
            Protocol::Responses => "responses",
            Protocol::Chat => "chat",
            Protocol::GenerateContent => "generate_content",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim();
        Self::ALL.into_iter().find(|p| p.as_str() == t).or(match t {
            "generateContent" => Some(Protocol::GenerateContent),
            _ => None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Protocol::Messages => "Anthropic Messages",
            Protocol::Responses => "OpenAI Responses",
            Protocol::Chat => "Chat Completions",
            Protocol::GenerateContent => "Gemini generateContent",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Protocol::Messages => "Messages",
            Protocol::Responses => "Responses",
            Protocol::Chat => "Chat",
            Protocol::GenerateContent => "Gemini",
        }
    }

    /// The contract surface this protocol maps to (agent-client-protocols.json).
    pub fn contract_surface(self) -> &'static str {
        match self {
            Protocol::Messages => "claude",
            Protocol::Responses | Protocol::Chat => "codex",
            Protocol::GenerateContent => "gemini",
        }
    }

    /// The request path this protocol uses, per §3.2.
    pub fn request_path(self, model: &str) -> String {
        match self {
            Protocol::Messages => "/v1/messages".to_string(),
            Protocol::Responses => "/v1/responses".to_string(),
            Protocol::Chat => "/v1/chat/completions".to_string(),
            Protocol::GenerateContent => format!("/v1beta/models/{}:streamGenerateContent", model),
        }
    }
}

/// How the runner reads an Agent's stdout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    ClaudeStreamJson,
    CodexJsonl,
    GenericJson,
    PlainText,
}

impl OutputFormat {
    pub const ALL: [OutputFormat; 4] = [
        OutputFormat::ClaudeStreamJson,
        OutputFormat::CodexJsonl,
        OutputFormat::GenericJson,
        OutputFormat::PlainText,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            OutputFormat::ClaudeStreamJson => "claude_stream_json",
            OutputFormat::CodexJsonl => "codex_jsonl",
            OutputFormat::GenericJson => "generic_json",
            OutputFormat::PlainText => "plain_text",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == s.trim())
    }

    pub fn label(self) -> &'static str {
        match self {
            OutputFormat::ClaudeStreamJson => "Claude stream-json（Claude Code、CodeBuddy）",
            OutputFormat::CodexJsonl => "Codex JSONL（codex exec --json）",
            OutputFormat::GenericJson => "通用 JSON 事件流",
            OutputFormat::PlainText => "纯文本",
        }
    }
}

/// One validation scenario run inside a matrix cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scenario {
    Basic,
    Tool,
    MultiTurn,
}

impl Scenario {
    pub const ALL: [Scenario; 3] = [Scenario::Basic, Scenario::Tool, Scenario::MultiTurn];

    pub fn as_str(self) -> &'static str {
        match self {
            Scenario::Basic => "basic",
            Scenario::Tool => "tool",
            Scenario::MultiTurn => "multi_turn",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s.trim())
    }

    pub fn label(self) -> &'static str {
        match self {
            Scenario::Basic => "基础对话",
            Scenario::Tool => "工具调用",
            Scenario::MultiTurn => "多轮续聊",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Scenario::Basic => "让模型计算两个随机数之和，只回复结果，验证请求、流式响应和终态",
            Scenario::Tool => "在工作目录放一个含随机口令的文件，要求用读文件工具读取并原样回复，验证工具调用和结果回传",
            Scenario::MultiTurn => "第一轮记住随机口令，第二轮用续聊参数追问，验证会话恢复和历史消息回放",
        }
    }

    /// Contract capabilities this scenario evidences when passed, per §6.7.
    /// `streaming` is added separately when the tap/probe observes a clean stream end.
    pub fn capabilities(self) -> &'static [&'static str] {
        match self {
            Scenario::Basic => &["basic_generation"],
            Scenario::Tool => &["tool_calling", "tool_result"],
            Scenario::MultiTurn => &["multi_turn", "session_resume"],
        }
    }

    pub fn list_to_csv(list: &[Scenario]) -> String {
        list.iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn list_from_csv(csv: &str) -> Vec<Scenario> {
        let mut out = Vec::new();
        for part in csv.split(',') {
            if let Some(s) = Scenario::parse(part) {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        out
    }
}

/// Status of one cell within a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellStatus {
    Queued,
    Running,
    Pass,
    Partial,
    Fail,
    Error,
    Cancelled,
}

impl CellStatus {
    pub const ALL: [CellStatus; 7] = [
        CellStatus::Queued,
        CellStatus::Running,
        CellStatus::Pass,
        CellStatus::Partial,
        CellStatus::Fail,
        CellStatus::Error,
        CellStatus::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CellStatus::Queued => "queued",
            CellStatus::Running => "running",
            CellStatus::Pass => "pass",
            CellStatus::Partial => "partial",
            CellStatus::Fail => "fail",
            CellStatus::Error => "error",
            CellStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|x| x.as_str() == s)
            .unwrap_or(CellStatus::Error)
    }

    pub fn label(self) -> &'static str {
        match self {
            CellStatus::Queued => "排队中",
            CellStatus::Running => "运行中",
            CellStatus::Pass => "通过",
            CellStatus::Partial => "部分通过",
            CellStatus::Fail => "失败",
            CellStatus::Error => "无法判定",
            CellStatus::Cancelled => "已取消",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            CellStatus::Queued => "queued",
            CellStatus::Running => "running",
            CellStatus::Pass => "pass",
            CellStatus::Partial => "partial",
            CellStatus::Fail => "fail",
            CellStatus::Error => "inconclusive",
            CellStatus::Cancelled => "cancelled",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, CellStatus::Queued | CellStatus::Running)
    }

    pub fn is_conclusive(self) -> bool {
        matches!(
            self,
            CellStatus::Pass | CellStatus::Partial | CellStatus::Fail
        )
    }
}

/// Outcome of one scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Pass,
    Fail,
    Error,
    Skipped,
    Cancelled,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pass => "pass",
            StepStatus::Fail => "fail",
            StepStatus::Error => "error",
            StepStatus::Skipped => "skipped",
            StepStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "pass" => StepStatus::Pass,
            "fail" => StepStatus::Fail,
            "skipped" => StepStatus::Skipped,
            "cancelled" => StepStatus::Cancelled,
            _ => StepStatus::Error,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            StepStatus::Pass => "通过",
            StepStatus::Fail => "失败",
            StepStatus::Error => "无法判定",
            StepStatus::Skipped => "跳过",
            StepStatus::Cancelled => "已取消",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Queued,
    Running,
    Done,
    Cancelled,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::Done => "done",
            RunStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "queued" => RunStatus::Queued,
            "running" => RunStatus::Running,
            "cancelled" => RunStatus::Cancelled,
            _ => RunStatus::Done,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RunStatus::Queued => "排队中",
            RunStatus::Running => "运行中",
            RunStatus::Done => "已完成",
            RunStatus::Cancelled => "已取消",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, RunStatus::Queued | RunStatus::Running)
    }
}

/// How a run was triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Manual,
    Schedule,
    VersionChange,
    Stale,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::Manual => "manual",
            Trigger::Schedule => "schedule",
            Trigger::VersionChange => "version_change",
            Trigger::Stale => "stale",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "schedule" => Trigger::Schedule,
            "version_change" => Trigger::VersionChange,
            "stale" => Trigger::Stale,
            _ => Trigger::Manual,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Trigger::Manual => "手动",
            Trigger::Schedule => "定时",
            Trigger::VersionChange => "版本变化",
            Trigger::Stale => "到期复验",
        }
    }
}

/// Router reconciliation outcome, per §6.13.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileStatus {
    Matched,
    Mismatch,
    Pending,
    Missing,
    Skipped,
}

impl ReconcileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ReconcileStatus::Matched => "matched",
            ReconcileStatus::Mismatch => "mismatch",
            ReconcileStatus::Pending => "pending",
            ReconcileStatus::Missing => "missing",
            ReconcileStatus::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "matched" => ReconcileStatus::Matched,
            "mismatch" => ReconcileStatus::Mismatch,
            "pending" => ReconcileStatus::Pending,
            "missing" => ReconcileStatus::Missing,
            "skipped" => ReconcileStatus::Skipped,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            ReconcileStatus::Matched => "一致",
            ReconcileStatus::Mismatch => "不一致",
            ReconcileStatus::Pending => "待确认",
            ReconcileStatus::Missing => "没找到",
            ReconcileStatus::Skipped => "跳过",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Environment {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub router_url: String,
    pub admin_email: String,
    pub default_base_url: String,
    pub default_api_key: String,
    pub read_token: String,
    pub allow_inference: bool,
    pub public: bool,
    pub public_title: String,
    pub public_title_en: String,
    pub revision: i64,
    pub notes: String,
    pub sort_order: i64,
}

impl Environment {
    pub fn public_title_for(&self, lang: &str) -> String {
        if lang == "en" && !self.public_title_en.is_empty() {
            self.public_title_en.clone()
        } else if !self.public_title.is_empty() {
            self.public_title.clone()
        } else {
            self.name.clone()
        }
    }
}

/// One SSH execution machine. Only the IP is operator-supplied; the other
/// fields exist so the scan can report precisely what was discovered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub id: i64,
    pub ip: String,
    pub ssh_user: String,
    pub ssh_port: i64,
    pub status: String,
    pub scan_json: String,
    pub last_scan_at: Option<i64>,
}

impl Machine {
    pub fn ssh_destination(&self) -> String {
        format!("{}@{}", self.ssh_user, self.ip)
    }
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub client_family: String,
    pub router_agent_key: String,
    pub protocol: Protocol,
    pub preset_key: Option<String>,
    pub binary_path: String,
    pub version_args: String,
    pub args_template: String,
    pub continue_template: String,
    pub env_template: String,
    pub files_template: String,
    pub output_format: OutputFormat,
    pub timeout_secs: i64,
    pub use_tap: bool,
    pub enabled: bool,
    pub public: bool,
    pub sort_order: i64,
    pub notes: String,
    pub last_version: String,
    pub last_binary_sha256: String,
    pub version_checked_at: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Provider {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub name_en: String,
    pub provider_type: String,
    pub family_id: String,
    pub icon: String,
    pub enabled: bool,
    pub public: bool,
    pub sort_order: i64,
    pub notes: String,
}

impl Provider {
    pub fn name_for(&self, lang: &str) -> String {
        if lang == "en" && !self.name_en.is_empty() {
            self.name_en.clone()
        } else {
            self.name.clone()
        }
    }
}

/// Where a provider is reached in one environment.
#[derive(Clone, Debug)]
pub struct Target {
    pub id: i64,
    pub provider_id: i64,
    pub environment_id: i64,
    pub base_url: String,
    pub api_key: String,
    pub share_id: String,
    pub protocols: Vec<Protocol>,
    pub model_messages: String,
    pub model_responses: String,
    pub model_chat: String,
    pub model_generate_content: String,
    pub min_interval_secs: i64,
    pub last_check_status: String,
    pub last_check_at: Option<i64>,
    pub notes: String,
    pub updated_at: i64,
}

impl Target {
    pub fn serves(&self, protocol: Protocol) -> bool {
        self.protocols.contains(&protocol)
    }

    pub fn model_for(&self, protocol: Protocol) -> &str {
        match protocol {
            Protocol::Messages => &self.model_messages,
            Protocol::Responses => &self.model_responses,
            Protocol::Chat => &self.model_chat,
            Protocol::GenerateContent => &self.model_generate_content,
        }
    }

    pub fn effective_base_url(&self, env: &Environment) -> String {
        let own = self.base_url.trim();
        let url = if own.is_empty() {
            env.default_base_url.trim()
        } else {
            own
        };
        url.trim_end_matches('/').to_string()
    }

    pub fn effective_api_key(&self, env: &Environment) -> String {
        let own = self.api_key.trim();
        if own.is_empty() {
            env.default_api_key.trim().to_string()
        } else {
            own.to_string()
        }
    }

    pub fn protocols_csv(&self) -> String {
        self.protocols
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn protocols_from_csv(csv: &str) -> Vec<Protocol> {
        let mut out = Vec::new();
        for part in csv.split(',') {
            if let Some(p) = Protocol::parse(part) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }
}

/// One invokable Router share, imported as a selectable card. A share that
/// exposes several providerTypes through different app surfaces produces one
/// row per providerType; selecting a card pins that share as the target of
/// the matching provider in this environment.
#[derive(Clone, Debug)]
pub struct ShareCard {
    pub id: i64,
    pub environment_id: i64,
    pub share_id: String,
    pub provider_type: String,
    pub share_name: String,
    pub description: String,
    pub provider_name: String,
    pub base_url: String,
    pub app_type: String,
    pub protocols: Vec<Protocol>,
    pub model_messages: String,
    pub model_responses: String,
    pub model_chat: String,
    pub model_generate_content: String,
    pub icon: String,
    pub icon_color: String,
    pub family_id: String,
    pub access: String,
    pub is_online: bool,
    pub can_invoke: bool,
    pub share_status: String,
    pub tokens_used: i64,
    pub token_limit: i64,
    pub parallel_limit: i64,
    pub active_requests: i64,
    pub requests_count: i64,
    pub expires_at: String,
    /// False when the latest Router sync no longer returned this share. Rows
    /// still referenced by a target are kept as ghosts so the operator sees
    /// why the matrix column started failing.
    pub present: bool,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

impl ShareCard {
    pub fn model_for(&self, protocol: Protocol) -> &str {
        match protocol {
            Protocol::Messages => &self.model_messages,
            Protocol::Responses => &self.model_responses,
            Protocol::Chat => &self.model_chat,
            Protocol::GenerateContent => &self.model_generate_content,
        }
    }

    pub fn protocols_csv(&self) -> String {
        self.protocols
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[derive(Clone, Debug)]
pub struct Run {
    pub id: i64,
    pub environment_id: i64,
    pub scope: String,
    pub scenarios: String,
    pub trigger: Trigger,
    pub status: RunStatus,
    pub total: i64,
    pub completed: i64,
    pub router_version: String,
    pub note: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct CellResult {
    pub id: i64,
    pub run_id: i64,
    pub environment_id: i64,
    pub agent_id: i64,
    pub provider_id: i64,
    pub status: CellStatus,
    pub summary: String,
    pub agent_version: String,
    pub binary_sha256: String,
    pub protocol: String,
    pub model: String,
    pub base_host: String,
    pub share_id: String,
    pub router_version: String,
    pub reconcile_status: Option<ReconcileStatus>,
    pub reconcile_detail: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct ScenarioResult {
    pub id: i64,
    pub cell_result_id: i64,
    pub scenario: String,
    pub status: StepStatus,
    pub reason_code: String,
    pub detail: String,
    pub attempts: i64,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
    pub command: String,
    pub expected: String,
    pub assistant_text: String,
    pub tool_calls: Option<i64>,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
    pub artifact_path: String,
    pub created_at: i64,
}

/// Runner and site settings, loaded from the `settings` key-value table.
/// Secrets (admin_password_hash) are handled by auth, not here.
#[derive(Clone, Debug)]
pub struct Settings {
    pub concurrency: i64,
    pub default_scenarios: Vec<Scenario>,
    pub retry_on_error: i64,
    pub retry_backoff_secs: i64,
    pub daily_invocation_budget: i64,
    pub paused: bool,
    /// Periodic resource refresh (machine scans + Router share syncs),
    /// independent of the matrix master switch: inventory freshness is not
    /// test execution.
    pub resource_sync_enabled: bool,
    pub stale_after_days: i64,
    pub keep_sandboxes: String,
    pub artifact_retention_days: i64,
    pub min_free_disk_mb: i64,
    pub public_base_url: String,
    pub default_public_env: String,
    pub public_show_models: bool,
    pub display_utc_offset_minutes: i64,
    pub embed_default_lang: String,
    pub embed_frame_ancestors: String,
    pub public_rate_limit_per_min: i64,
    pub schedule: String,
    pub auto_run_on_version_change: bool,
    pub version_check_interval_mins: i64,
    pub webhook_url: String,
    pub contract_source_url: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            concurrency: 2,
            default_scenarios: Scenario::ALL.to_vec(),
            retry_on_error: 1,
            retry_backoff_secs: 30,
            daily_invocation_budget: 400,
            paused: true,
            resource_sync_enabled: true,
            stale_after_days: 60,
            keep_sandboxes: "failed".to_string(),
            artifact_retention_days: 30,
            min_free_disk_mb: 2048,
            // Empty means "not pinned": embed snippets and SVG footers are
            // derived from the request's own Host, so the service works under
            // any domain or bare IP:port without configuration. Operators can
            // still pin a canonical public URL in settings or via
            // `--public-base-url` when the advertised address should differ
            // from the access address.
            public_base_url: String::new(),
            default_public_env: String::new(),
            public_show_models: false,
            display_utc_offset_minutes: 480,
            embed_default_lang: "zh".to_string(),
            embed_frame_ancestors: "*".to_string(),
            public_rate_limit_per_min: 600,
            schedule: "off".to_string(),
            auto_run_on_version_change: false,
            version_check_interval_mins: 60,
            webhook_url: String::new(),
            contract_source_url: "https://raw.githubusercontent.com/Xiechengqi/tokenswitch-client/main/assets/contract/provider-client-compatibility.json".to_string(),
        }
    }
}

/// How a write-only secret field changes on save.
#[derive(Clone, Debug)]
pub enum KeyUpdate {
    Keep,
    Set(String),
    Clear,
}

impl KeyUpdate {
    pub fn from_form(value: &str, clear: bool) -> Self {
        if clear {
            KeyUpdate::Clear
        } else if value.trim().is_empty() {
            KeyUpdate::Keep
        } else {
            KeyUpdate::Set(value.trim().to_string())
        }
    }

    pub fn apply(self, current: &str) -> String {
        match self {
            KeyUpdate::Keep => current.to_string(),
            KeyUpdate::Set(v) => v,
            KeyUpdate::Clear => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_roundtrips() {
        for p in Protocol::ALL {
            assert_eq!(Protocol::parse(p.as_str()), Some(p));
        }
        assert_eq!(
            Protocol::parse("generateContent"),
            Some(Protocol::GenerateContent)
        );
        for f in OutputFormat::ALL {
            assert_eq!(OutputFormat::parse(f.as_str()), Some(f));
        }
        for s in Scenario::ALL {
            assert_eq!(Scenario::parse(s.as_str()), Some(s));
        }
        for c in CellStatus::ALL {
            assert_eq!(CellStatus::parse(c.as_str()), c);
        }
        for r in [
            ReconcileStatus::Matched,
            ReconcileStatus::Mismatch,
            ReconcileStatus::Pending,
            ReconcileStatus::Missing,
            ReconcileStatus::Skipped,
        ] {
            assert_eq!(ReconcileStatus::parse(r.as_str()), Some(r));
        }
    }

    #[test]
    fn protocol_surface_mapping() {
        assert_eq!(Protocol::Messages.contract_surface(), "claude");
        assert_eq!(Protocol::Responses.contract_surface(), "codex");
        assert_eq!(Protocol::Chat.contract_surface(), "codex");
        assert_eq!(Protocol::GenerateContent.contract_surface(), "gemini");
    }

    #[test]
    fn scenario_capabilities_match_contract() {
        assert!(Scenario::Basic.capabilities().contains(&"basic_generation"));
        assert!(Scenario::Tool.capabilities().contains(&"tool_calling"));
        assert!(Scenario::Tool.capabilities().contains(&"tool_result"));
        assert!(Scenario::MultiTurn.capabilities().contains(&"multi_turn"));
        assert!(Scenario::MultiTurn
            .capabilities()
            .contains(&"session_resume"));
    }

    #[test]
    fn key_update_semantics() {
        assert!(matches!(KeyUpdate::from_form("", false), KeyUpdate::Keep));
        assert!(matches!(
            KeyUpdate::from_form("x", false),
            KeyUpdate::Set(_)
        ));
        assert!(matches!(KeyUpdate::from_form("x", true), KeyUpdate::Clear));
        assert_eq!(KeyUpdate::Keep.apply("old"), "old");
        assert_eq!(KeyUpdate::Set("n".into()).apply("old"), "n");
        assert_eq!(KeyUpdate::Clear.apply("old"), "");
    }
}
