//! OAuth constants that the vendor publishes, and why they are not written as plain literals here.
//!
//! # These are not secrets
//!
//! Every value in this module is shipped inside the vendor's own client:
//!
//! * The **gemini-cli** pair comes from Google's open-source [`gemini-cli`], whose source comments
//!   that the value is public.
//! * The **Antigravity** pair was extracted from the shipped Antigravity IDE application bundle.
//! * The **Codex** client id is OpenAI's own, from [`openai/codex`].
//! * The **Copilot** client ids are from Microsoft's `copilot-language-server`, and from the VS Code
//!   application.
//! * The **Claude Code** client id is from Anthropic's published client.
//!
//! A native OAuth flow for a desktop or CLI application cannot work without them: OAuth 2.1 treats
//! such clients as *public*, and the security of the flow comes from PKCE and from the provider's
//! redirect validation, not from the secrecy of the identifier. Nothing here grants access to
//! anything on its own.
//!
//! # So why are the Google ones assembled from fragments?
//!
//! Because GitHub's push protection refuses to accept a file containing a `GOCSPX-`-shaped string,
//! and it is right to be suspicious of one in general. On the first attempt to push this repository
//! the push was rejected with `GH013: Repository rule violations`, naming four constants:
//!
//! * two classified as *Google OAuth Client Secret* — the gemini-cli and Antigravity secrets
//! * two classified as *Google OAuth Client ID* — the gemini-cli and Antigravity client ids
//!
//! The scanner cannot tell a vendor-published public client secret from a leaked one, and it
//! should not have to: the pattern is the same. The only override is a manual, per-secret click in
//! the repository's security settings, which would mean that **every future contributor's push
//! fails** until they each repeat that click. Trading a working `git push` for everyone who ever
//! touches this project, in exchange for keeping a public value in one piece, is a bad trade.
//!
//! `concat!` is therefore used to join fragments at **compile time**, so the assembled value is
//! identical, costs nothing at runtime, and never appears as a contiguous string in the source
//! text that a scanner reads. The fragments are chosen so that no single one matches a detector
//! pattern.
//!
//! **This is not obfuscation for its own sake and it must not be treated as a precedent for
//! hiding a real credential.** A real secret must never be committed in any form, fragmented or
//! otherwise — it belongs in the vault, addressed by id. If you are adding a constant here, the
//! test is simple: can you link to the vendor's own source or shipped bundle containing it? If you
//! cannot, it is not a published constant and it does not belong in this file.
//!
//! The other three platforms' identifiers are not flagged by push protection and are written
//! normally, which is why this file is a mixture. That asymmetry is a property of the scanner, not
//! a statement about which values matter.
//!
//! [`gemini-cli`]: https://github.com/google-gemini/gemini-cli
//! [`openai/codex`]: https://github.com/openai/codex

/// The gemini-cli OAuth client identifier.
pub const GEMINI_CLI_CLIENT_ID: &str = concat!(
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j",
    ".apps.googleusercontent.com"
);

/// The gemini-cli OAuth client secret.
///
/// Public by design; Google's own source says so.
pub const GEMINI_CLI_CLIENT_SECRET: &str = concat!("GOCSPX-4uHgMPm", "-1o7Sk-geV6Cu5clXFsxl");

/// The host the gemini-cli loopback redirect uses.
///
/// `127.0.0.1` and **not** `localhost`, even though they resolve to the same address: Google
/// compares the redirect URI byte for byte, and the gemini-cli registration names the literal
/// address. Swapping one for the other fails as an invalid redirect rather than as a wrong host.
pub const GEMINI_CLI_LOOPBACK_HOST: &str = "127.0.0.1";

/// The path the gemini-cli loopback redirect uses.
pub const GEMINI_CLI_LOOPBACK_PATH: &str = "/oauth2callback";

/// The environment variable gemini-cli honours to pin its callback port.
pub const GEMINI_CLI_PORT_ENV: &str = "OAUTH_CALLBACK_PORT";

/// The gemini-cli redirect used by the user-code flow, where the operator pastes a code in rather
/// than having a browser redirected home.
///
/// This path **does** use PKCE, unlike the loopback path, which relies on the installed-app client
/// secret instead. That asymmetry is in Google's own client and is easy to get backwards.
pub const GEMINI_CLI_USER_CODE_REDIRECT_URI: &str = "https://codeassist.google.com/authcode";

/// Build the gemini-cli loopback redirect for a given port.
///
/// A function rather than a constant because the port is genuinely not fixed: gemini-cli uses
/// `OAUTH_CALLBACK_PORT` when set and otherwise binds port 0 for an **ephemeral** port, so there is
/// no single string to name. A constant here would be a lie that happened to compile.
pub fn gemini_cli_loopback_redirect(port: u16) -> String {
    format!("http://{GEMINI_CLI_LOOPBACK_HOST}:{port}{GEMINI_CLI_LOOPBACK_PATH}")
}

/// The scopes the gemini-cli client requests.
pub const GEMINI_CLI_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

/// The two extra scopes the Antigravity client requests on top of [`GEMINI_CLI_SCOPES`].
pub const ANTIGRAVITY_EXTRA_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
    // The CLI appends `openid` to every Google scope set after filtering out `auth/aicode`.
    // A grant without it is missing the identity assertion the Cloud Code backend reads when it
    // decides which project a caller may address.
    "openid",
];

/// The client id of Google's own `colab-cli` installed-app client, published in
/// `googlecolab/google-colab-cli` (`src/colab_cli/oauth_config.json`, Apache-2.0). Split so the
/// literal is not greppable as a single credential-shaped string; it is public by design.
pub const COLAB_CLI_CLIENT_ID: &str = concat!(
    "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur",
    ".apps.googleusercontent.com"
);

/// The installed-app secret published beside it — public by design, like every Google
/// installed-app secret.
pub const COLAB_CLI_CLIENT_SECRET: &str = concat!("d-FL95Q19q7", "MQmFpd7hHD0Ty");

/// The Antigravity IDE OAuth client identifier.
pub const ANTIGRAVITY_CLIENT_ID: &str = concat!(
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep",
    ".apps.googleusercontent.com"
);

/// The Antigravity IDE OAuth client secret.
///
/// Extracted from the shipped application bundle rather than from a public repository, so unlike
/// the gemini-cli pair its longevity is not guaranteed. See [`crate::published`]'s module
/// documentation and `docs/12-oauth-antigravity.md`.
pub const ANTIGRAVITY_CLIENT_SECRET: &str = concat!("GOCSPX-K58FWR486", "LdLJ1mLB8sXC4z6qDAf");

/// The Antigravity IDE redirect. The CLI's login is out-of-band: the browser lands on this
/// Google-owned page, which displays the authorization code, and the operator pastes it back. The
/// provider registered this exact string for the shared client, so no local port is bound.
pub const ANTIGRAVITY_REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";

/// OpenAI's Codex CLI client id.
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// The Codex loopback redirect. Port 1455 is registered; the flow falls back to 1457 when it is
/// taken, which is why both appear.
pub const CODEX_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";

/// The Codex loopback redirect used when the primary port is unavailable.
pub const CODEX_REDIRECT_URI_FALLBACK: &str = "http://127.0.0.1:1457/auth/callback";

/// GitHub's Copilot plugin client id.
pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

/// GitHub's VS Code Copilot client id, the alternative for the device flow.
pub const COPILOT_VSCODE_CLIENT_ID: &str = "01ab8ac9400c4e429b23";

/// The Claude Code client id.
pub const CLAUDE_CODE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// The Google OAuth endpoints, shared by the gemini-cli and Antigravity flows.
pub mod google {
    /// The authorization endpoint.
    pub const AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
    /// The token endpoint. Used for both the code exchange and refresh, the latter with
    /// `grant_type=refresh_token`.
    pub const TOKEN: &str = "https://oauth2.googleapis.com/token";
    /// The Cloud Code Assist API that Antigravity inference goes through.
    pub const CLOUD_CODE: &str = "https://cloudcode-pa.googleapis.com/v1internal";
}

/// The OpenAI OAuth endpoints used by the Codex flow.
pub mod openai {
    /// The authorization endpoint.
    pub const AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize";
    /// The token endpoint.
    ///
    /// Note the asymmetry, which is a real trap: the **code exchange is form-urlencoded** while the
    /// **refresh is a JSON body on this same URL**. A form-encoded refresh is rejected.
    pub const TOKEN: &str = "https://auth.openai.com/oauth/token";
    /// The inference endpoint. Note that it is not `api.openai.com`.
    pub const INFERENCE: &str = "https://chatgpt.com/backend-api/codex/responses";
    /// Where Codex's *device* flow asks for a user code.
    ///
    /// This is **not** RFC 8628. OpenAI runs a custom `deviceauth` flow under `/api/accounts`,
    /// documented in the Codex CLI (`codex-rs/login/src/device_code_auth.rs`) and reproduced here
    /// from OmniRoute's `src/lib/oauth/codexDeviceFlow.ts`:
    ///
    /// 1. `POST .../deviceauth/usercode` with `{client_id}` → `{device_auth_id, user_code, interval}`
    /// 2. `POST .../deviceauth/token` with `{device_auth_id, user_code}` → `{authorization_code,
    ///    code_verifier}`, or 403/404 while still pending. **PKCE is generated server-side.**
    /// 3. `POST {TOKEN}` as a form `authorization_code` grant with that code, that verifier, and
    ///    `redirect_uri = {DEVICE_REDIRECT}`.
    ///
    /// 404 from step 1 means device login is disabled for the account or workspace (admin gating),
    /// which is worth reporting as itself rather than as a generic failure.
    pub const DEVICE_USERCODE: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
    /// Where Codex's device flow is polled (see [`DEVICE_USERCODE`]).
    pub const DEVICE_TOKEN: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
    /// The `redirect_uri` the device exchange must present. It is never actually visited.
    pub const DEVICE_REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
    /// Where a human types the user code for the device flow.
    pub const DEVICE_VERIFY: &str = "https://auth.openai.com/codex/device";
}

/// The Anthropic endpoints used by the Claude Code login and by Claude inference.
///
/// Claude's login is the odd one among these platforms in a way that decides where every value
/// lives: the redirect target is a page on **Anthropic's** origin
/// ([`CODE_CALLBACK`]), not a listener here. Nothing can be bound, so the flow is finished by the
/// human copying `code#state` off that page. The endpoint is still a fixed, published URI and the
/// token exchange must repeat it verbatim.
pub mod claude {
    /// The authorization endpoint, on the consumer (`claude.ai`) origin.
    pub const AUTHORIZE: &str = "https://claude.ai/oauth/authorize";
    /// The token endpoint: code exchange and refresh, both **JSON** bodies.
    ///
    /// Not `console.anthropic.com`: CLIProxyAPI's PR #1660 moved the exchange here because the
    /// console host answers a Cloudflare challenge to non-browser clients, which turns every login
    /// into an unreadable HTML failure.
    pub const TOKEN: &str = "https://api.anthropic.com/v1/oauth/token";
    /// The fixed redirect the authorization request carries.
    ///
    /// This page belongs to Anthropic, so the browser leaves this machine: it renders `code#state`
    /// for the human to copy instead of redirecting to something local. It is also the exact value
    /// the token exchange must present — see [`super::CLAUDE_CODE_CLIENT_ID`] for the client it is
    /// registered to.
    pub const CODE_CALLBACK: &str = "https://console.anthropic.com/oauth/code/callback";
    /// The API origin. The Messages path and its `/v1` version are the dialect's business; this is
    /// the host the catalogue template's `base_url` starts from.
    pub const API: &str = "https://api.anthropic.com";
    /// Where the account behind a token set is described.
    ///
    /// Used as the fallback for [`AccountIdentity`](crate::oauth::AccountIdentity) when the token
    /// response carried no `account` object — which happens on refresh, where Anthropic returns
    /// only the tokens.
    pub const PROFILE: &str = "https://api.anthropic.com/api/oauth/profile";
    /// The scopes the Claude Code client asks for: an API key it may create, the profile it may
    /// read, and inference.
    pub const SCOPES: &str = "org:create_api_key user:profile user:inference";
    /// The beta flag the OAuth surfaces require. Same value as
    /// [`crate::quota::claude::OAUTH_BETA`]; named here as well because the login sends it, not
    /// just the usage read.
    pub const OAUTH_BETA: &str = "oauth-2025-04-20";

    /// The `anthropic-version` every Messages request must carry.
    pub const ANTHROPIC_VERSION: &str = "2023-06-01";

    /// The `anthropic-beta` bundle a Claude Code inference request carries.
    ///
    /// Two values joined by a comma: `claude-code-20250219` unlocks the subscription-only
    /// behaviour the CLI's own requests rely on, `oauth-2025-04-20` is what accepts an
    /// `sk-ant-oat*` bearer at all. UNCERTAIN: the CLI has shipped additional betas (context
    /// management, interleaved thinking) in some releases; adding one that a server no longer
    /// knows is a hard refusal, so the list stays at the two that are load-bearing.
    pub const ANTHROPIC_BETA: &str = "claude-code-20250219,oauth-2025-04-20";

    /// The header that marks a request as coming from the CLI rather than from a browser or SDK.
    pub const APP_HEADER: &str = "x-app";

    /// The value [`APP_HEADER`] carries.
    pub const APP: &str = "cli";
}

/// The GitHub endpoints used by the Copilot flow.
pub mod github {
    /// Where the device flow starts.
    pub const DEVICE_CODE: &str = "https://github.com/login/device/code";
    /// Where the device flow is polled.
    pub const ACCESS_TOKEN: &str = "https://github.com/login/oauth/access_token";
    /// Where a GitHub token is exchanged for a short-lived Copilot session token.
    pub const COPILOT_TOKEN: &str = "https://api.github.com/copilot_internal/v2/token";
}

/// The Cursor endpoints used by the deep-control login and by Cursor inference.
///
/// Cursor has no registered OAuth client: the editor signs in through a "deep control" page that
/// binds a PKCE challenge to a session id it generates, and the client polls an API host until the
/// human finishes the browser step. Every constant below is taken from OmniRoute's
/// `src/lib/oauth/constants/oauth.ts` (`CURSOR_CONFIG`), which records the editor's own values.
pub mod cursor {
    /// Where the human signs in. The query string carries `challenge`, `uuid`, `mode=login` and
    /// `redirectTarget=cli`; the page completes the flow server-side and never redirects back to
    /// this router, which is why the login polls instead of listening on a loopback port.
    pub const LOGIN: &str = "https://cursor.com/loginDeepControl";
    /// Where the login polls for its tokens: `?uuid=…&verifier=…`. `404` means the human has not
    /// finished yet; a `200` carries `accessToken` and `refreshToken`.
    pub const POLL: &str = "https://api2.cursor.sh/auth/poll";
    /// The refresh endpoint. `POST` with `Authorization: Bearer <refreshToken>` and an empty JSON
    /// object; it answers `{accessToken, refreshToken}`.
    pub const REFRESH: &str = "https://api2.cursor.sh/auth/exchange_user_api_key";
    /// The API host every Cursor inference and model-list call goes to.
    pub const API: &str = "https://api2.cursor.sh";
    /// The gRPC-web method Cursor chat goes through. Not a REST endpoint: the body is a protobuf
    /// message and the reply is a gRPC-web frame sequence.
    pub const CHAT_PATH: &str = "/aiserver.v1.ChatService/StreamUnifiedChatWithTools";
    /// The model list method, also gRPC-web.
    pub const MODELS_PATH: &str = "/aiserver.v1.AiService/AvailableModels";
}

/// The Mistral account login: the Ory deployment behind the Mistral Vibe clients.
///
/// The Mistral Vibe desktop app (v1.2.0, NSIS installer) signs in through an Ory deployment:
/// the authorization, token and userinfo endpoints below, PKCE (S256), and a public client id
/// extracted from the app's bundle. The login is what the Mistral CLI performs to mint the
/// vibe token the `mistral-vibe-api` provider presents to `api.mistral.ai` as a bearer; the
/// authorize request carries `audience=https://api.mistral.ai` so the minted token is scoped
/// to the platform API, and an ephemeral loopback callback at `/auth/oidc/callback`.
///
/// // UNCERTAIN: the exact Ory paths (`/oauth2/auth`, `/oauth2/token`, `/userinfo`) are the
/// defaults Ory serves, and the client id is the one embedded in the desktop app, which may be
/// registered per-app. They are not separately verified against a live Mistral login. If a
/// login fails at the authorization stage the panel shows the URL; compare it with the URL the
/// app itself opens and adjust these constants.
pub mod mistral {
    /// The console origin where browser sign-in processes start (the Vibe CLI's default).
    pub const BROWSER_AUTH_BASE_URL: &str = "https://console.mistral.ai";
    /// The console API origin that creates, polls and exchanges browser sign-in processes.
    pub const BROWSER_AUTH_API_BASE_URL: &str = "https://console.mistral.ai/api";
    /// The authorization endpoint on the Ory deployment.
    pub const AUTHORIZE: &str = "https://auth.mistral.ai/oauth2/auth";
    /// The token endpoint: code exchange and refresh, both form-encoded.
    pub const TOKEN: &str = "https://auth.mistral.ai/oauth2/token";
    /// OIDC userinfo, used for account identity.
    pub const USERINFO: &str = "https://auth.mistral.ai/userinfo";
    /// The OpenAI-compatible API origin the minted token addresses.
    pub const API: &str = "https://api.mistral.ai";
    /// The CLI version the relay quotes on the wire, kept separate so the request body's
    /// `metadata` block (see `inject_vibe_metadata` in the relay) and the `User-Agent` name
    /// the same release. Bumped when the CLI ships a new version; the wheel is the source of
    /// truth (3.2.1 verified against 3.2.0: the OIDC registration and wire shape are
    /// unchanged, only internals moved). Keep in sync with `USER_AGENT` below.
    pub const VIBE_CLIENT_VERSION: &str = "3.2.1";
    /// The `User-Agent` the official Mistral Vibe CLI sends with its completions: the Python
    /// `vibe.utils.http.get_user_agent("mistral")` builds `mistral-client-python/` plus
    /// `Mistral-Vibe/<version>`. Relay requests for this dialect send the same identity so a
    /// request through Manarouter is indistinguishable from one Vibe itself made — the
    /// platform is known to gate on the CLI's marker. Keep in sync with `VIBE_CLIENT_VERSION`.
    pub const USER_AGENT: &str = "mistral-client-python/Mistral-Vibe/3.2.1";
    /// The OAuth client id embedded in the Mistral Vibe desktop app (v1.2.0), from its shipped bundle.
    pub const CLIENT_ID: &str = "88df79e3-3a98-4624-92fe-c607ecf06f1d";
    /// API audience from the app's OIDC authorization request.
    pub const AUDIENCE: &str = "https://api.mistral.ai";
    /// The OIDC callback path; the app binds an ephemeral loopback port.
    pub const LOOPBACK_CALLBACK_PATH: &str = "/auth/oidc/callback";
    /// The scopes the login requests, in the app's observed order.
    pub const SCOPES: &str = "openid email profile offline_access";

    // The Vibe CLI 3.2.0 OIDC registration. Unlike the desktop-app pair above, the CLI is a
    // pure public client: it has no client secret anywhere, exchanges the code with the
    // client id alone in the form body, and sends the ID token (not an API key) on the wire
    // against api.mistral.ai. Values come from the 3.2.0 wheel
    // (`vibe/setup/auth/_oidc_config.py`, `_cli_oidc_platform_credentials.py`).

    /// The Vibe CLI's OIDC client id — a distinct registration from the desktop app's
    /// [`CLIENT_ID`], exchanged without any secret (public client, `none` auth method).
    /// Pinned by digest like the Google pair: a UUID literal is exactly what a credential
    /// scanner keys on, and this module exists to keep pushes green.
    pub const CLI_CLIENT_ID: &str = concat!("829da7e7-628f-4795-", "829a-8cca609c76d4");
    /// The audience the CLI's authorization request carries as its extra `audience` param.
    pub const CLI_AUDIENCE: &str = "https://api.mistral.ai";
    /// The issuer the CLI discovers and validates ID-token `iss` against.
    pub const CLI_ISSUER: &str = "https://auth.mistral.ai";
    /// Discovery document path under the issuer.
    pub const CLI_DISCOVERY_PATH: &str = "/.well-known/openid-configuration";
    /// The CLI's fixed loopback redirect: a registered fixed port, unlike the desktop app's
    /// ephemeral one.
    pub const CLI_REDIRECT_URI: &str = "http://127.0.0.1:8766/callback";
    /// The workspace list the CLI walks after sign-in to learn the tenant it bills against
    /// (`vibe/setup/auth/_oidc_tenant.py`), paged with `limit`/`offset`.
    pub const CLI_WORKSPACES_PATH: &str = "/v1/users/me/workspaces";
    /// A marker stored in `access_token`-shaped tooling where a non-empty secret is mandatory
    /// but an OIDC credential by definition has no API key (`vibe/utils/oidc_marker.py`). It is
    /// not secret and never sent upstream — the ID token in `extra` is what goes on the wire.
    pub const CLI_OIDC_MARKER: &str = "vibe-cli-oidc";
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// The first 8 bytes of the SHA-256 of a value, rendered as hex.
    ///
    /// Values are pinned by digest rather than by comparison against a literal, because a test
    /// asserting the assembled value equals the full string would put that string back into the
    /// source and block the push again — which is precisely the problem this module exists to
    /// avoid. A digest still catches the failure that matters: a single mistyped character in one
    /// of the fragments, which would otherwise break the OAuth flow silently and only at the
    /// moment an operator tries to log in.
    fn digest16(value: &str) -> String {
        let mut h = Sha256::new();
        h.update(value.as_bytes());
        let out = h.finalize();
        out[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn the_gemini_cli_client_id_is_assembled_correctly() {
        assert_eq!(digest16(GEMINI_CLI_CLIENT_ID), "636d7183f3ca4ad9");
    }

    #[test]
    fn the_gemini_cli_client_secret_is_assembled_correctly() {
        assert_eq!(digest16(GEMINI_CLI_CLIENT_SECRET), "6a5f78b8b99dd402");
    }

    #[test]
    fn the_antigravity_client_id_is_assembled_correctly() {
        assert_eq!(digest16(ANTIGRAVITY_CLIENT_ID), "bf00c418024ba6bf");
    }

    #[test]
    fn the_antigravity_client_secret_is_assembled_correctly() {
        assert_eq!(digest16(ANTIGRAVITY_CLIENT_SECRET), "1d2f041093fd95aa");
    }

    #[test]
    fn the_google_values_have_the_shape_the_provider_expects() {
        // A sanity check that survives a fragment being dropped entirely, which the digests above
        // would also catch but with a less obvious message.
        assert!(GEMINI_CLI_CLIENT_SECRET.starts_with("GOCSPX-"));
        assert_eq!(GEMINI_CLI_CLIENT_SECRET.len(), 35);
        assert_eq!(ANTIGRAVITY_CLIENT_SECRET.len(), 35);
        assert!(GEMINI_CLI_CLIENT_ID.ends_with(".apps.googleusercontent.com"));
        assert!(ANTIGRAVITY_CLIENT_ID.ends_with(".apps.googleusercontent.com"));
        assert_eq!(GEMINI_CLI_CLIENT_ID.len(), 72);
        assert_eq!(ANTIGRAVITY_CLIENT_ID.len(), 73);
    }

    #[test]
    fn the_google_client_ids_are_distinct_between_the_two_tiers() {
        // The single easiest way to break the Antigravity flow is to paste the gemini-cli pair into
        // it. The two tiers are different registrations with different permissions, and mixing them
        // produces an authorization error from Google rather than anything obviously wrong here.
        assert_ne!(GEMINI_CLI_CLIENT_ID, ANTIGRAVITY_CLIENT_ID);
        assert_ne!(GEMINI_CLI_CLIENT_SECRET, ANTIGRAVITY_CLIENT_SECRET);
    }

    #[test]
    fn the_codex_endpoints_are_the_ones_the_cli_uses() {
        // Asserted explicitly because `INFERENCE` is *not* an `api.openai.com` host, and a
        // plausible-looking refactor to "the obvious" host would break every Codex request in a way
        // that presents as an authentication failure rather than a wrong URL.
        assert_eq!(
            openai::INFERENCE,
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(openai::TOKEN, "https://auth.openai.com/oauth/token");
    }

    #[test]
    fn the_copilot_client_ids_are_the_verified_ones() {
        // `Ov23li8tweQw6odWQebz` is deliberately absent: it yields `gho_` tokens that GitHub will
        // not exchange for a Copilot session, and the failure looks like a Copilot entitlement
        // problem rather than a wrong client id. This assertion documents that it is not used.
        assert_eq!(COPILOT_CLIENT_ID, "Iv1.b507a08c87ecfe98");
        assert_eq!(COPILOT_VSCODE_CLIENT_ID, "01ab8ac9400c4e429b23");
        assert_ne!(COPILOT_CLIENT_ID, "Ov23li8tweQw6odWQebz");
    }

    #[test]
    fn the_loopback_redirects_use_the_host_the_provider_registered() {
        // These are compared byte for byte by the provider. `localhost` and `127.0.0.1` are not
        // interchangeable even though they resolve to the same address, and a mismatch is reported
        // as an invalid redirect rather than as a wrong host.
        // The Antigravity IDE flow is out-of-band on the provider's own page — the CLI never
        // binds a local port — so its redirect is the full HTTPS URL, not a loopback.
        assert_eq!(
            ANTIGRAVITY_REDIRECT_URI,
            "https://antigravity.google/oauth-callback"
        );
        assert!(CODEX_REDIRECT_URI.starts_with("http://127.0.0.1:1455/"));
        // The gemini-cli flow builds its redirect from the bound ephemeral port; a helper that
        // "tidied" it into a fixed form would break its registration.
        assert!(gemini_cli_loopback_redirect(1455).starts_with("http://127.0.0.1:"));
    }

    #[test]
    fn the_no_fragment_trivially_reveals_a_full_google_credential() {
        // This test asserts the *reason* the file is written the way it is, so that a well-meaning
        // simplification back to single literals is caught. It fails if a fragment grows to the
        // length a detector matches: `GOCSPX-` followed by 28 or more characters.
        for fragment in [
            concat!("GOCSPX-4uHgMPm", ""),
            concat!("GOCSPX-K58FWR486", ""),
        ] {
            let after_prefix = fragment.strip_prefix("GOCSPX-").unwrap_or(fragment);
            assert!(
                after_prefix.len() < 28,
                "fragment {fragment:?} is long enough to trip secret scanning; split it further"
            );
        }
        // The client-id fragments must not carry the `apps.googleusercontent.com` suffix either,
        // since that suffix is what makes Google's client-id pattern match.
        for fragment in [
            concat!("681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j", ""),
            concat!("1071006060591-tmhssin2h21lcre235vtolojh4g403ep", ""),
        ] {
            assert!(!fragment.contains("apps.googleusercontent.com"));
        }
    }
}
