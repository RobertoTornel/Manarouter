use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum Dialect {
    OpenAi = 0,
    Anthropic = 1,
    Google = 2,
    Codex = 3,
    Copilot = 4,
    Antigravity = 5,
    CommandCodeGo = 6,
    GoogleAiStudio = 7,
    ModalVllm = 8,
    Cursor = 9,
    Zcode = 10,
    ClaudeCli = 11,
    MistralVibeApi = 13,
    Freebuff = 12,
    Freecode = 14,
}

impl Dialect {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::OpenAi,
            1 => Self::Anthropic,
            2 => Self::Google,
            3 => Self::Codex,
            4 => Self::Copilot,
            5 => Self::Antigravity,
            6 => Self::CommandCodeGo,
            7 => Self::GoogleAiStudio,
            8 => Self::ModalVllm,
            9 => Self::Cursor,
            10 => Self::Zcode,
            11 => Self::ClaudeCli,
            12 => Self::Freebuff,
            13 => Self::MistralVibeApi,
            14 => Self::Freecode,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::Antigravity => "antigravity",
            Self::CommandCodeGo => "command-code-go",
            Self::GoogleAiStudio => "google-ai-studio",
            Self::ModalVllm => "modal-vllm",
            Self::Cursor => "cursor",
            Self::Zcode => "zcode",
            Self::ClaudeCli => "claude-cli",
            Self::Freebuff => "freebuff",
            Self::MistralVibeApi => "mistral-vibe-api",
            Self::Freecode => "freecode",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Some(match s.as_str() {
            "openai" | "openai-compatible" | "openai_compatible" | "oa" | "compatible" => {
                Self::OpenAi
            }
            "anthropic" | "anthropic-compatible" | "claude" | "messages" => Self::Anthropic,
            "claude-cli" | "claudecli" | "claude-code" | "claudecode" => Self::ClaudeCli,
            "google" | "generativelanguage" => Self::Google,
            "gemini" | "google-ai-studio" | "googleaistudio" | "ai-studio" | "aistudio" => {
                Self::GoogleAiStudio
            }
            "codex" | "chatgpt" | "chatgpt-codex" => Self::Codex,
            "copilot" | "github-copilot" | "githubcopilot" => Self::Copilot,
            "antigravity" | "agy" | "gemini-code-assist" | "cloudcode" => Self::Antigravity,
            "command-code-go" | "cmdgo" => Self::CommandCodeGo,
            "modal-vllm" | "modal" | "modalvllm" => Self::ModalVllm,
            "cursor" | "cursor-agent" | "cursoragent" => Self::Cursor,
            "zcode" | "z-code" | "zcode-plan" => Self::Zcode,
            "freebuff" | "codebuff" => Self::Freebuff,
            "mistral-vibe-api" | "vibe-api" | "mistralapi" | "mistral-api" => Self::MistralVibeApi,
            "freecode" | "free-code" => Self::Freecode,
            _ => return None,
        })
    }

    #[inline]
    pub const fn is_passthrough_to(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::OpenAi, Self::OpenAi)
                | (Self::OpenAi, Self::MistralVibeApi)
                | (Self::MistralVibeApi, Self::MistralVibeApi)
                | (Self::Anthropic, Self::Anthropic)
        )
    }

    #[inline]
    pub const fn force_stream(self) -> bool {
        matches!(
            self,
            Self::Codex | Self::Antigravity | Self::Cursor | Self::Freebuff
        )
    }

    pub const ALL: [Dialect; 15] = [
        Self::OpenAi,
        Self::Anthropic,
        Self::Google,
        Self::Codex,
        Self::Copilot,
        Self::Antigravity,
        Self::CommandCodeGo,
        Self::GoogleAiStudio,
        Self::ModalVllm,
        Self::Cursor,
        Self::Zcode,
        Self::ClaudeCli,
        Self::Freebuff,
        Self::MistralVibeApi,
        Self::Freecode,
    ];

    pub const RETIRED: [Dialect; 2] = [Self::Antigravity, Self::Freebuff];

    pub const fn is_retired(self) -> bool {
        matches!(self, Self::Antigravity | Self::Freebuff)
    }

    pub const fn retirement(self) -> Option<&'static str> {
        match self {
            Self::Antigravity => Some("Google Antigravity"),
            Self::Freebuff => Some("Freebuff"),
            _ => None,
        }
    }

    pub fn retirement_by_id(id: &str) -> Option<&'static str> {
        match id.trim() {
            "antigravity" => Some("Google Antigravity"),
            "freebuff" => Some("Freebuff"),
            _ => None,
        }
    }

    pub const fn expressible_reasoning_levels(self) -> &'static [ReasoningLevel] {
        match self {
            Self::OpenAi
            | Self::MistralVibeApi
            | Self::Copilot
            | Self::CommandCodeGo
            | Self::Codex
            | Self::ModalVllm => &NAMED_EFFORT_LEVELS,
            Self::Anthropic
            | Self::Google
            | Self::Antigravity
            | Self::GoogleAiStudio
            | Self::Zcode
            | Self::ClaudeCli
            | Self::Freecode => &ReasoningLevel::ALL,
            Self::Cursor | Self::Freebuff => &NO_REASONING_LEVELS,
        }
    }

    pub fn supports_reasoning_level(self, level: ReasoningLevel) -> bool {
        self.expressible_reasoning_levels().contains(&level)
    }

    #[inline]
    pub const fn always_reasons(self) -> bool {
        matches!(self, Self::Codex)
    }
}

const NO_REASONING_LEVELS: [ReasoningLevel; 1] = [ReasoningLevel::None];

const NAMED_EFFORT_LEVELS: [ReasoningLevel; 6] = [
    ReasoningLevel::None,
    ReasoningLevel::Minimal,
    ReasoningLevel::Low,
    ReasoningLevel::Medium,
    ReasoningLevel::High,
    ReasoningLevel::XHigh,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum Capability {
    Chat = 0,
    Responses = 1,
    Embeddings = 2,
    AudioTranscription = 3,
    AudioSpeech = 4,
    ImagesGenerations = 5,
    Models = 6,
    Messages = 7,
    ToolCalling = 8,
    Reasoning = 9,
    Vision = 10,
    AudioTranslation = 11,
    ImagesEdits = 12,
    ImagesVariations = 13,
    Moderations = 14,
    Video = 15,
    Realtime = 16,
    VectorStores = 17,
    Containers = 18,
    FineTuning = 19,
    Evals = 20,
    Search = 21,
    Ocr = 22,
}

impl Capability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Ocr => "ocr",
            Self::AudioTranscription => "audio.transcription",
            Self::AudioSpeech => "audio.speech",
            Self::ImagesGenerations => "images.generations",
            Self::Models => "models",
            Self::Messages => "messages",
            Self::ToolCalling => "tool-calling",
            Self::Reasoning => "reasoning",
            Self::Vision => "vision",
            Self::AudioTranslation => "audio.translation",
            Self::ImagesEdits => "images.edits",
            Self::ImagesVariations => "images.variations",
            Self::Moderations => "moderations",
            Self::Video => "video",
            Self::Realtime => "realtime",
            Self::VectorStores => "vector-stores",
            Self::Containers => "containers",
            Self::FineTuning => "fine-tuning",
            Self::Evals => "evals",
            Self::Search => "search",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Some(match s.as_str() {
            "chat" | "chat-completions" | "chat_completions" => Self::Chat,
            "responses" | "response" | "responses-api" => Self::Responses,
            "embeddings" | "embedding" => Self::Embeddings,
            "audio.transcription" | "audio-transcription" | "transcription" | "stt" => {
                Self::AudioTranscription
            }
            "audio.speech" | "audio-speech" | "speech" | "tts" => Self::AudioSpeech,
            "images.generations" | "images-generations" | "images" | "image-generation" => {
                Self::ImagesGenerations
            }
            "models" | "model-list" => Self::Models,
            "messages" | "anthropic-messages" => Self::Messages,
            "tool-calling" | "tools" | "function-calling" => Self::ToolCalling,
            "reasoning" | "thinking" => Self::Reasoning,
            "vision" | "image-input" => Self::Vision,
            "audio.translation" | "audio-translation" | "translation" => Self::AudioTranslation,
            "images.edits" | "images-edits" | "image-edit" => Self::ImagesEdits,
            "images.variations" | "images-variations" | "image-variation" => Self::ImagesVariations,
            "moderations" | "moderation" => Self::Moderations,
            "video" | "videos" | "video-generation" => Self::Video,
            "realtime" | "real-time" | "realtime-api" => Self::Realtime,
            "vector-stores" | "vector.stores" | "vector-store" => Self::VectorStores,
            "containers" | "container" => Self::Containers,
            "fine-tuning" | "fine.tuning" | "finetuning" => Self::FineTuning,
            "ocr" => Self::Ocr,
            "evals" | "eval" | "evaluations" => Self::Evals,
            "search" | "web-search" => Self::Search,
            _ => return None,
        })
    }

    pub const fn routes(self) -> &'static [RouteKind] {
        match self {
            Self::Chat => &[RouteKind::ChatCompletions],
            Self::Responses => &[RouteKind::Responses],
            Self::Embeddings => &[RouteKind::Embeddings],
            Self::AudioTranscription => &[RouteKind::AudioTranscription],
            Self::AudioSpeech => &[RouteKind::AudioSpeech, RouteKind::VoiceList],
            Self::ImagesGenerations => &[RouteKind::ImagesGenerations],
            Self::Models => &[RouteKind::Models],
            Self::Messages => &[RouteKind::Messages, RouteKind::CountTokens],
            Self::AudioTranslation => &[RouteKind::AudioTranslation],
            Self::ImagesEdits => &[RouteKind::ImagesEdits],
            Self::ImagesVariations => &[RouteKind::ImagesVariations],
            Self::Moderations => &[RouteKind::Moderations],
            Self::Video => &[
                RouteKind::VideoCreate,
                RouteKind::VideoRetrieve,
                RouteKind::VideoContent,
            ],
            Self::Realtime => &[RouteKind::RealtimeClientSecrets, RouteKind::RealtimeCalls],
            Self::ToolCalling | Self::Reasoning | Self::Vision => &[],
            Self::VectorStores | Self::Containers | Self::FineTuning | Self::Evals => &[],
            Self::Search => &[RouteKind::Search],
            Self::Ocr => &[RouteKind::Ocr],
        }
    }

    pub const fn for_route(route: RouteKind) -> Self {
        route.capability()
    }

    pub const BASELINE: [Capability; 1] = [Capability::Chat];

    pub const ALL: [Capability; 23] = [
        Self::Chat,
        Self::Responses,
        Self::Embeddings,
        Self::AudioTranscription,
        Self::AudioSpeech,
        Self::ImagesGenerations,
        Self::Models,
        Self::Messages,
        Self::ToolCalling,
        Self::Reasoning,
        Self::Vision,
        Self::AudioTranslation,
        Self::ImagesEdits,
        Self::ImagesVariations,
        Self::Moderations,
        Self::Video,
        Self::Realtime,
        Self::VectorStores,
        Self::Containers,
        Self::FineTuning,
        Self::Evals,
        Self::Search,
        Self::Ocr,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum RouteKind {
    ChatCompletions = 0,
    Responses = 1,
    Embeddings = 2,
    AudioTranscription = 3,
    AudioSpeech = 4,
    ImagesGenerations = 5,
    Models = 6,
    Messages = 7,
    CountTokens = 8,
    AudioTranslation = 9,
    ImagesEdits = 10,
    ImagesVariations = 11,
    Moderations = 12,
    VideoCreate = 13,
    VideoRetrieve = 14,
    VideoContent = 15,
    RealtimeClientSecrets = 16,
    RealtimeCalls = 17,
    Search = 18,
    Ocr = 19,
    VoiceList = 20,
}

impl RouteKind {
    #[inline]
    pub const fn client_dialect(self) -> Dialect {
        match self {
            Self::ChatCompletions
            | Self::Responses
            | Self::Embeddings
            | Self::Ocr
            | Self::VoiceList
            | Self::AudioTranscription
            | Self::AudioSpeech
            | Self::ImagesGenerations
            | Self::Models
            | Self::AudioTranslation
            | Self::ImagesEdits
            | Self::ImagesVariations
            | Self::Moderations
            | Self::VideoCreate
            | Self::VideoRetrieve
            | Self::VideoContent
            | Self::RealtimeClientSecrets
            | Self::RealtimeCalls
            | Self::Search => Dialect::OpenAi,
            Self::Messages | Self::CountTokens => Dialect::Anthropic,
        }
    }

    pub const fn capability(self) -> Capability {
        match self {
            Self::ChatCompletions => Capability::Chat,
            Self::Responses => Capability::Responses,
            Self::Embeddings => Capability::Embeddings,
            Self::Ocr => Capability::Ocr,
            Self::VoiceList => Capability::AudioSpeech,
            Self::AudioTranscription => Capability::AudioTranscription,
            Self::AudioSpeech => Capability::AudioSpeech,
            Self::ImagesGenerations => Capability::ImagesGenerations,
            Self::Models => Capability::Models,
            Self::Messages | Self::CountTokens => Capability::Messages,
            Self::AudioTranslation => Capability::AudioTranslation,
            Self::ImagesEdits => Capability::ImagesEdits,
            Self::ImagesVariations => Capability::ImagesVariations,
            Self::Moderations => Capability::Moderations,
            Self::VideoCreate | Self::VideoRetrieve | Self::VideoContent => Capability::Video,
            Self::RealtimeClientSecrets | Self::RealtimeCalls => Capability::Realtime,
            Self::Search => Capability::Search,
        }
    }

    #[inline]
    pub const fn has_request_body(self) -> bool {
        !matches!(
            self,
            Self::Models | Self::VideoRetrieve | Self::VideoContent
        )
    }

    #[inline]
    pub const fn is_hedgeable(self) -> bool {
        matches!(
            self,
            Self::ChatCompletions | Self::Responses | Self::Messages
        )
    }

    #[inline]
    pub const fn is_sse_capable(self) -> bool {
        matches!(
            self,
            Self::ChatCompletions | Self::Responses | Self::Messages
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat.completions",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Ocr => "ocr",
            Self::VoiceList => "audio.voices",
            Self::AudioTranscription => "audio.transcriptions",
            Self::AudioSpeech => "audio.speech",
            Self::ImagesGenerations => "images.generations",
            Self::Models => "models",
            Self::Messages => "messages",
            Self::CountTokens => "messages.count-tokens",
            Self::AudioTranslation => "audio.translations",
            Self::ImagesEdits => "images.edits",
            Self::ImagesVariations => "images.variations",
            Self::Moderations => "moderations",
            Self::VideoCreate => "video.create",
            Self::VideoRetrieve => "video.retrieve",
            Self::VideoContent => "video.content",
            Self::RealtimeClientSecrets => "realtime.client-secrets",
            Self::RealtimeCalls => "realtime.calls",
            Self::Search => "search",
        }
    }

    pub fn as_config_key(&self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Ocr => "ocr",
            Self::VoiceList => "voice-list",
            Self::AudioTranscription => "audio-transcription",
            Self::AudioSpeech => "audio-speech",
            Self::ImagesGenerations => "images-generations",
            Self::Models => "models",
            Self::Messages => "messages",
            Self::CountTokens => "count-tokens",
            Self::AudioTranslation => "audio-translation",
            Self::ImagesEdits => "images-edits",
            Self::ImagesVariations => "images-variations",
            Self::Moderations => "moderations",
            Self::VideoCreate => "video-create",
            Self::VideoRetrieve => "video-retrieve",
            Self::VideoContent => "video-content",
            Self::RealtimeClientSecrets => "realtime-client-secrets",
            Self::RealtimeCalls => "realtime-calls",
            Self::Search => "search",
        }
    }

    pub const ALL: [RouteKind; 21] = [
        Self::ChatCompletions,
        Self::Responses,
        Self::Embeddings,
        Self::AudioTranscription,
        Self::AudioSpeech,
        Self::ImagesGenerations,
        Self::Models,
        Self::Messages,
        Self::CountTokens,
        Self::AudioTranslation,
        Self::ImagesEdits,
        Self::ImagesVariations,
        Self::Moderations,
        Self::VideoCreate,
        Self::VideoRetrieve,
        Self::VideoContent,
        Self::RealtimeClientSecrets,
        Self::RealtimeCalls,
        Self::Search,
        Self::Ocr,
        Self::VoiceList,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "type")]
#[derive(Default)]
pub enum AuthKind {
    #[default]
    Bearer,
    ApiKeyHeader {
        #[serde(default = "default_api_key_header")]
        header: String,
    },
    Header {
        name: String,
        #[serde(default)]
        prefix: String,
    },
    QueryParam {
        #[serde(default = "default_query_param")]
        param: String,
    },
    Modal,
    #[serde(rename = "oauth")]
    OAuth {
        #[serde(default)]
        platform: String,
    },
}

fn default_api_key_header() -> String {
    "x-api-key".to_string()
}

fn default_query_param() -> String {
    "key".to_string()
}

impl AuthKind {
    #[inline]
    pub const fn is_oauth(&self) -> bool {
        matches!(self, Self::OAuth { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum KeyStrategy {
    #[default]
    Priority = 0,
    RoundRobin = 1,
    Random = 2,
    LeastUsed = 3,
}

impl KeyStrategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Priority => "priority",
            Self::RoundRobin => "round-robin",
            Self::Random => "random",
            Self::LeastUsed => "least-used",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "priority" | "first" | "fill-first" => Self::Priority,
            "round-robin" | "roundrobin" | "rr" | "rotate" => Self::RoundRobin,
            "random" | "rand" => Self::Random,
            "least-used" | "leastused" | "least" | "lru" => Self::LeastUsed,
            _ => return None,
        })
    }

    pub const ALL: [KeyStrategy; 4] = [
        Self::Priority,
        Self::RoundRobin,
        Self::Random,
        Self::LeastUsed,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum ComboStrategy {
    #[default]
    Priority = 0,
    RoundRobin = 1,
    ResetAwarePriority = 2,
}

impl ComboStrategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Priority => "priority",
            Self::RoundRobin => "round-robin",
            Self::ResetAwarePriority => "reset-aware-priority",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "priority" | "fill-first" | "ordered" => Self::Priority,
            "round-robin" | "roundrobin" | "rr" => Self::RoundRobin,
            "reset-aware-priority" | "reset-aware" | "resetaward" | "quota-aware" => {
                Self::ResetAwarePriority
            }
            _ => return None,
        })
    }

    #[inline]
    pub const fn needs_availability(self) -> bool {
        matches!(self, Self::ResetAwarePriority)
    }

    pub const ALL: [ComboStrategy; 3] =
        [Self::Priority, Self::RoundRobin, Self::ResetAwarePriority];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum WinnerMetric {
    #[default]
    FirstResponseByte = 0,
    FirstCompleteToken = 1,
}

impl WinnerMetric {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FirstResponseByte => "first-response-byte",
            Self::FirstCompleteToken => "first-complete-token",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "first-response-byte" | "first-byte" | "ttfb" | "byte" => Self::FirstResponseByte,
            "first-complete-token" | "first-token" | "token" | "delta" => Self::FirstCompleteToken,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "mode")]
pub enum WinnerFailMode {
    RerunExcluding {
        #[serde(default = "default_max_rounds")]
        max_rounds: u8,
    },
    PickHighestPassed,
    PickHighestPassedDifferentProvider,
    StableFallback {
        step: u16,
    },
}

fn default_max_rounds() -> u8 {
    2
}

impl Default for WinnerFailMode {
    fn default() -> Self {
        Self::PickHighestPassed
    }
}

impl WinnerFailMode {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::RerunExcluding { .. } => "rerun-excluding",
            Self::PickHighestPassed => "pick-highest-passed",
            Self::PickHighestPassedDifferentProvider => "pick-highest-passed-different-provider",
            Self::StableFallback { .. } => "stable-fallback",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum MidstreamPolicy {
    #[default]
    Restart = 0,
    Terminate = 1,
}

impl MidstreamPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::Terminate => "terminate",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "restart" | "retry" | "resume" => Self::Restart,
            "terminate" | "fail" | "error" | "close" => Self::Terminate,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum AffinityMode {
    #[default]
    FirstSystemAndUser = 0,
    HeaderOnly = 1,
    HeaderOrContent = 2,
    Off = 3,
}

impl AffinityMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FirstSystemAndUser => "first-system-and-user",
            Self::HeaderOnly => "header-only",
            Self::HeaderOrContent => "header-or-content",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "first-system-and-user" | "content" | "hash" => Self::FirstSystemAndUser,
            "header-only" | "header" => Self::HeaderOnly,
            "header-or-content" | "both" => Self::HeaderOrContent,
            "off" | "none" | "stateless" => Self::Off,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum WindowKind {
    Rolling = 0,
    Fixed = 1,
    ProviderDeclared = 2,
}

impl WindowKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rolling => "rolling",
            Self::Fixed => "fixed",
            Self::ProviderDeclared => "provider-declared",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "rolling" | "sliding" => Self::Rolling,
            "fixed" | "aligned" | "calendar" => Self::Fixed,
            "provider-declared" | "declared" | "upstream" => Self::ProviderDeclared,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum AccountState {
    Ready = 0,
    Disabled = 1,
    RateLimited = 2,
    Backoff = 3,
    AuthFailed = 4,
    QuotaExhausted = 5,
}

impl AccountState {
    #[inline]
    pub const fn is_usable(self) -> bool {
        matches!(self, Self::Ready)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Disabled => "disabled",
            Self::RateLimited => "rate-limited",
            Self::Backoff => "backoff",
            Self::AuthFailed => "auth-failed",
            Self::QuotaExhausted => "quota-exhausted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum ProviderHealth {
    Unconfigured = 0,
    Healthy = 1,
    Degraded = 2,
    Dead = 3,
}

impl ProviderHealth {
    #[inline]
    pub const fn from_counts(total: usize, usable: usize) -> Self {
        if total == 0 {
            Self::Unconfigured
        } else if usable == 0 {
            Self::Dead
        } else if usable == total {
            Self::Healthy
        } else {
            Self::Degraded
        }
    }

    #[inline]
    pub const fn is_serviceable(self) -> bool {
        matches!(self, Self::Healthy | Self::Degraded)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Dead => "dead",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum ReasoningLevel {
    None = 0,
    Minimal = 1,
    Low = 2,
    Medium = 3,
    High = 4,
    #[serde(rename = "xhigh")]
    XHigh = 5,
    Ultra = 6,
    Max = 7,
}

impl ReasoningLevel {
    pub const ALL: [ReasoningLevel; 8] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Ultra,
        Self::Max,
    ];

    #[inline]
    pub const fn rank(self) -> u8 {
        self as u8
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Ultra => "ultra",
            Self::Max => "max",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "none" => Self::None,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" | "x-high" | "extra-high" | "extrahigh" => Self::XHigh,
            "ultra" => Self::Ultra,
            "max" => Self::Max,
            _ => return None,
        })
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::None,
            1 => Self::Minimal,
            2 => Self::Low,
            3 => Self::Medium,
            4 => Self::High,
            5 => Self::XHigh,
            6 => Self::Ultra,
            7 => Self::Max,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum InputModality {
    Text = 0,
    Image = 1,
    Audio = 2,
    Video = 3,
    Pdf = 4,
    File = 5,
}

impl InputModality {
    pub const ALL: [InputModality; 6] = [
        Self::Text,
        Self::Image,
        Self::Audio,
        Self::Video,
        Self::Pdf,
        Self::File,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Pdf => "pdf",
            Self::File => "file",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Some(match s.as_str() {
            "text" => Self::Text,
            "image" => Self::Image,
            "audio" => Self::Audio,
            "video" => Self::Video,
            "pdf" => Self::Pdf,
            "file" => Self::File,
            _ => return None,
        })
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Text,
            1 => Self::Image,
            2 => Self::Audio,
            3 => Self::Video,
            4 => Self::Pdf,
            5 => Self::File,
            _ => return None,
        })
    }
}
