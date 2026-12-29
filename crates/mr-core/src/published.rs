pub const GEMINI_CLI_CLIENT_ID: &str = concat!(
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j",
    ".apps.googleusercontent.com"
);

pub const GEMINI_CLI_CLIENT_SECRET: &str = concat!("GOCSPX-4uHgMPm", "-1o7Sk-geV6Cu5clXFsxl");

pub const GEMINI_CLI_LOOPBACK_HOST: &str = "127.0.0.1";

pub const GEMINI_CLI_LOOPBACK_PATH: &str = "/oauth2callback";

pub const GEMINI_CLI_PORT_ENV: &str = "OAUTH_CALLBACK_PORT";

pub const GEMINI_CLI_USER_CODE_REDIRECT_URI: &str = "https://codeassist.google.com/authcode";

pub fn gemini_cli_loopback_redirect(port: u16) -> String {
    format!("http://{GEMINI_CLI_LOOPBACK_HOST}:{port}{GEMINI_CLI_LOOPBACK_PATH}")
}

pub const GEMINI_CLI_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

pub const ANTIGRAVITY_EXTRA_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
    "openid",
];

pub const COLAB_CLI_CLIENT_ID: &str = concat!(
    "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur",
    ".apps.googleusercontent.com"
);

pub const COLAB_CLI_CLIENT_SECRET: &str = concat!("d-FL95Q19q7", "MQmFpd7hHD0Ty");

pub const ANTIGRAVITY_CLIENT_ID: &str = concat!(
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep",
    ".apps.googleusercontent.com"
);

pub const ANTIGRAVITY_CLIENT_SECRET: &str = concat!("GOCSPX-K58FWR486", "LdLJ1mLB8sXC4z6qDAf");

pub const ANTIGRAVITY_REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";

pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

pub const CODEX_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";

pub const CODEX_REDIRECT_URI_FALLBACK: &str = "http://127.0.0.1:1457/auth/callback";

pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

pub const COPILOT_VSCODE_CLIENT_ID: &str = "01ab8ac9400c4e429b23";

pub const CLAUDE_CODE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

pub mod google {
    pub const AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
    pub const TOKEN: &str = "https://oauth2.googleapis.com/token";
    pub const CLOUD_CODE: &str = "https://cloudcode-pa.googleapis.com/v1internal";
}

pub mod openai {
    pub const AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize";
    pub const TOKEN: &str = "https://auth.openai.com/oauth/token";
    pub const INFERENCE: &str = "https://chatgpt.com/backend-api/codex/responses";
    pub const DEVICE_USERCODE: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
    pub const DEVICE_TOKEN: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
    pub const DEVICE_REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
    pub const DEVICE_VERIFY: &str = "https://auth.openai.com/codex/device";
}

pub mod claude {
    pub const AUTHORIZE: &str = "https://claude.ai/oauth/authorize";
    pub const TOKEN: &str = "https://api.anthropic.com/v1/oauth/token";
    pub const CODE_CALLBACK: &str = "https://console.anthropic.com/oauth/code/callback";
    pub const API: &str = "https://api.anthropic.com";
    pub const PROFILE: &str = "https://api.anthropic.com/api/oauth/profile";
    pub const SCOPES: &str = "org:create_api_key user:profile user:inference";
    pub const OAUTH_BETA: &str = "oauth-2025-04-20";

    pub const ANTHROPIC_VERSION: &str = "2023-06-01";

    pub const ANTHROPIC_BETA: &str = "claude-code-20250219,oauth-2025-04-20";

    pub const APP_HEADER: &str = "x-app";

    pub const APP: &str = "cli";
}

pub mod github {
    pub const DEVICE_CODE: &str = "https://github.com/login/device/code";
    pub const ACCESS_TOKEN: &str = "https://github.com/login/oauth/access_token";
    pub const COPILOT_TOKEN: &str = "https://api.github.com/copilot_internal/v2/token";
}

pub mod cursor {
    pub const LOGIN: &str = "https://cursor.com/loginDeepControl";
    pub const POLL: &str = "https://api2.cursor.sh/auth/poll";
    pub const REFRESH: &str = "https://api2.cursor.sh/auth/exchange_user_api_key";
    pub const API: &str = "https://api2.cursor.sh";
    pub const CHAT_PATH: &str = "/aiserver.v1.ChatService/StreamUnifiedChatWithTools";
    pub const MODELS_PATH: &str = "/aiserver.v1.AiService/AvailableModels";
}

pub mod mistral {
    pub const BROWSER_AUTH_BASE_URL: &str = "https://console.mistral.ai";
    pub const BROWSER_AUTH_API_BASE_URL: &str = "https://console.mistral.ai/api";
    pub const AUTHORIZE: &str = "https://auth.mistral.ai/oauth2/auth";
    pub const TOKEN: &str = "https://auth.mistral.ai/oauth2/token";
    pub const USERINFO: &str = "https://auth.mistral.ai/userinfo";
    pub const API: &str = "https://api.mistral.ai";
    macro_rules! define_vibe_version {
        ($v:literal) => {
            pub const VIBE_CLIENT_VERSION: &str = $v;
            pub const USER_AGENT: &str = concat!("mistral-client-python/Mistral-Vibe/", $v);
        };
    }

    define_vibe_version!("3.2.1");
    pub const CLIENT_ID: &str = "88df79e3-3a98-4624-92fe-c607ecf06f1d";
    pub const AUDIENCE: &str = "https://api.mistral.ai";
    pub const LOOPBACK_CALLBACK_PATH: &str = "/auth/oidc/callback";
    pub const SCOPES: &str = "openid email profile offline_access";

    pub const CLI_CLIENT_ID: &str = concat!("829da7e7-628f-4795-", "829a-8cca609c76d4");
    pub const CLI_AUDIENCE: &str = "https://api.mistral.ai";
    pub const CLI_ISSUER: &str = "https://auth.mistral.ai";
    pub const CLI_DISCOVERY_PATH: &str = "/.well-known/openid-configuration";
    pub const CLI_REDIRECT_URI: &str = "http://127.0.0.1:8766/callback";
    pub const CLI_WORKSPACES_PATH: &str = "/v1/users/me/workspaces";
    pub const CLI_OIDC_MARKER: &str = "vibe-cli-oidc";
}
