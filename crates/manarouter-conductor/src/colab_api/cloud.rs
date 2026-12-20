use std::time::Duration;

use axum::{extract::State, Json};
use futures_util::{stream, StreamExt};
use mr_core::oauth::flow::{Http, OAuthHttp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    stored_grant, ColabError, ColabErrorResponse, ColabState, OAuthGrant, COLAB_QUOTA_PROJECT,
};
use crate::api::TypedJson;

const RESOURCE_MANAGER: &str = "https://cloudresourcemanager.googleapis.com";
const SERVICE_USAGE: &str = "https://serviceusage.googleapis.com/v1";
const COLAB_SERVICE: &str = "colaboratory.googleapis.com";
const CLOUD_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const USE_PROJECT: &str = "serviceusage.services.use";
const ENABLE_SERVICE: &str = "serviceusage.services.enable";
const PROJECT_LABEL: &str = "manarouter-colab";
const SETUP_TIMEOUT: Duration = Duration::from_secs(40);

pub(super) async fn projects(
    State(state): State<ColabState>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let grant = cloud_grant(&state).await?;
    let page = Cloud::new(transport()?, &grant).projects().await?;
    Ok(Json(page.payload(&grant.quota_project)))
}

#[derive(Deserialize)]
pub(super) struct SelectProject {
    sign_in_project: String,
}

pub(super) async fn select_existing(
    State(state): State<ColabState>,
    TypedJson(body): TypedJson<SelectProject>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let payload = tokio::time::timeout(
        SETUP_TIMEOUT,
        select_project(&state, transport()?, &body.sign_in_project),
    )
    .await
    .map_err(|_| {
        ColabError::Timeout(
            "Checking Cloud projects timed out. Choose a project to continue setup.".into(),
        )
    })??;
    Ok(Json(payload))
}

async fn select_project(
    state: &ColabState,
    transport: &dyn OAuthHttp,
    sign_in_project: &str,
) -> Result<Value, ColabError> {
    let grant = cloud_grant(state).await?;
    if grant.automatic_project.as_deref() != Some(sign_in_project) {
        return Err(automatic_project_changed());
    }
    let cloud = Cloud::new(transport, &grant);
    let mut page = cloud.projects().await?;
    if grant.quota_project != COLAB_QUOTA_PROJECT {
        return Ok(page.payload(&grant.quota_project));
    }
    let Some((project, enabled)) = cloud.pick_project(&mut page.projects).await else {
        return Ok(page.payload(&grant.quota_project));
    };
    if !enabled {
        cloud.activate_service(&project).await?;
    }
    save_quota_project(state, &grant, &project).await?;
    Ok(page.payload(&project))
}

#[derive(Serialize)]
struct ProjectOption {
    id: String,
    label: String,
    managed_by_manarouter: bool,
}

struct ProjectPage {
    projects: Vec<ProjectOption>,
    no_projects: bool,
}

impl ProjectPage {
    fn payload(self, quota_project: &str) -> Value {
        let current = (quota_project != COLAB_QUOTA_PROJECT).then_some(quota_project);
        json!({"projects": self.projects, "quota_project": current, "no_projects": self.no_projects})
    }
}

#[derive(Deserialize)]
pub(super) struct ProjectRequest {
    project: String,
    #[serde(default)]
    automatic: bool,
}

pub(super) async fn create_project(
    State(state): State<ColabState>,
    TypedJson(body): TypedJson<ProjectRequest>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let project = body.project.trim();
    let grant = cloud_grant(&state).await?;
    check_automatic_project(&grant, project, body.automatic)?;
    let cloud = Cloud::new(transport()?, &grant);
    tokio::time::timeout(Duration::from_secs(60), cloud.create_project(project))
        .await
        .map_err(|_| ColabError::Timeout(format!(
            "Google is still creating {project}. Check it in Google Cloud Console or retry enabling the Colab API on this project."
        )))??;
    Ok(Json(json!({"project": project})))
}

pub(super) async fn enable(
    State(state): State<ColabState>,
    TypedJson(body): TypedJson<ProjectRequest>,
) -> Result<Json<Value>, ColabErrorResponse> {
    let project = body.project.trim();
    let setup = configure(&state, transport()?, project, body.automatic);
    tokio::time::timeout(SETUP_TIMEOUT, setup)
        .await
        .map_err(|_| ColabError::Timeout(
            "Google is taking longer to enable the Colab API. Retry setup to check the project's current state.".into(),
        ))??;
    Ok(Json(json!({"quota_project": project})))
}

async fn configure(
    state: &ColabState,
    transport: &dyn OAuthHttp,
    project: &str,
    automatic: bool,
) -> Result<(), ColabError> {
    if !valid_project(project) {
        return Err(ColabError::Bad(
            "Enter a Google Cloud project ID or number.".into(),
        ));
    }
    let grant = cloud_grant(state).await?;
    check_automatic_project(&grant, project, automatic)?;
    Cloud::new(transport, &grant).enable_colab(project).await?;
    save_quota_project(state, &grant, project).await
}

async fn save_quota_project(
    state: &ColabState,
    grant: &OAuthGrant,
    project: &str,
) -> Result<(), ColabError> {
    let vault = state.vault.as_ref().ok_or_else(|| {
        ColabError::NoCredential("Colab setup requires a saved Google sign-in.".into())
    })?;
    let mut vault = vault.lock().await;
    let mut saved = stored_grant(&vault, &state.credential_id)?;
    // A concurrent sign-in or project change must keep its own quota project.
    if saved.access_token.as_deref() != Some(&grant.access_token)
        || (saved.quota_project() != grant.quota_project && saved.quota_project() != project)
    {
        return Err(ColabError::CredentialRead(
            "The Colab sign-in or quota project changed during setup. Retry with the current sign-in.".into(),
        ));
    }
    if saved.quota_project.as_deref() != Some(project) {
        saved.quota_project = Some(project.to_owned());
        let serialized = serde_json::to_string(&saved)
            .map_err(|_| ColabError::Internal("Could not encode the Colab grant.".into()))?;
        vault.put_and_flush(&state.credential_id, &serialized)
            .map_err(|_| ColabError::CredentialRead(
                "Google enabled the API, but the quota project could not be saved. Retry setup.".into(),
            ))?;
    }
    Ok(())
}

fn check_automatic_project(
    grant: &OAuthGrant,
    project: &str,
    automatic: bool,
) -> Result<(), ColabError> {
    if automatic
        && (grant.automatic_project.as_deref() != Some(project)
            || (grant.quota_project != COLAB_QUOTA_PROJECT && grant.quota_project != project))
    {
        return Err(automatic_project_changed());
    }
    Ok(())
}

fn automatic_project_changed() -> ColabError {
    ColabError::Bad(
        "The Colab sign-in or quota project changed. Choose a project to continue setup.".into(),
    )
}

fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= 63
        && project
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn colab_service(project: &str) -> String {
    format!("{SERVICE_USAGE}/projects/{project}/services/{COLAB_SERVICE}")
}

fn transport() -> Result<&'static Http, ColabError> {
    Http::shared()
        .map_err(|_| ColabError::Internal("Could not start the Google Cloud client.".into()))
}

async fn cloud_grant(state: &ColabState) -> Result<OAuthGrant, ColabError> {
    let grant = state.resolver.resolve(false).await?;
    if !grant.scopes.is_empty() && !grant.scopes.iter().any(|scope| scope == CLOUD_SCOPE) {
        return Err(ColabError::ScopeInsufficient {
            required: CLOUD_SCOPE,
            present: grant.scopes,
        });
    }
    Ok(grant)
}

struct Cloud<'a> {
    transport: &'a dyn OAuthHttp,
    authorization: String,
}

impl<'a> Cloud<'a> {
    fn new(transport: &'a dyn OAuthHttp, grant: &OAuthGrant) -> Self {
        Self {
            transport,
            authorization: format!("Bearer {}", grant.access_token),
        }
    }

    async fn request(&self, url: &str, body: Option<String>) -> Result<Value, ColabError> {
        let headers = [("authorization", self.authorization.as_str())];
        let reply = match body {
            Some(body) => self.transport.post_json(url, &headers, body).await,
            None => self.transport.get(url, &headers).await,
        }
        .map_err(|_| ColabError::Upstream(0, "could not contact Google Cloud.".into()))?;
        let data: Value = serde_json::from_str(&reply.body).map_err(|_| {
            ColabError::Upstream(
                reply.status,
                "Google Cloud returned an unreadable response.".into(),
            )
        })?;
        if !(200..300).contains(&reply.status) {
            let message = match reply.status {
                401 => "Google Cloud rejected the sign-in. Sign in with Google again.",
                403 => "Google Cloud refused access. Check your project permissions or enable the Colab API in Google Cloud Console.",
                404 => "Google Cloud could not find the project or the service.",
                409 => "Google Cloud already has this project ID or is processing its creation. Check it in Google Cloud Console.",
                429 => "Google Cloud is limiting requests or the account has reached its quota.",
                _ => "Google Cloud could not complete the request.",
            };
            return Err(ColabError::Upstream(reply.status, message.into()));
        }
        Ok(data)
    }

    async fn projects(&self) -> Result<ProjectPage, ColabError> {
        let response = self
            .request(
                &format!("{RESOURCE_MANAGER}/v3/projects:search?pageSize=100"),
                None,
            )
            .await?;
        let page = response["projects"].as_array();
        let no_projects = response.is_object()
            && (response.get("projects").is_none() || page.is_some_and(Vec::is_empty))
            && (response.get("nextPageToken").is_none()
                || response["nextPageToken"].as_str() == Some(""));
        let projects = page
            .into_iter()
            .flatten()
            .filter(|project| project["state"] == "ACTIVE")
            .filter_map(|project| {
                let id = project["projectId"].as_str()?;
                if !valid_project(id) {
                    return None;
                }
                Some(ProjectOption {
                    id: id.to_owned(),
                    label: project["displayName"].as_str().unwrap_or(id).to_owned(),
                    managed_by_manarouter: project["labels"]["managed-by"] == PROJECT_LABEL,
                })
            })
            .collect();
        Ok(ProjectPage {
            projects,
            no_projects,
        })
    }

    async fn pick_project(&self, projects: &mut [ProjectOption]) -> Option<(String, bool)> {
        projects.sort_unstable_by(|a, b| {
            b.managed_by_manarouter
                .cmp(&a.managed_by_manarouter)
                .then_with(|| a.id.cmp(&b.id))
        });
        let ids: Vec<_> = projects.iter().map(|project| project.id.clone()).collect();
        let mut candidates = stream::iter(ids)
            .map(|project| async move {
                let state = self.project_state(&project).await;
                (project, state)
            })
            .buffered(4);
        let mut disabled = None;
        while let Some((project, state)) = candidates.next().await {
            match state {
                Some(true) => return Some((project, true)),
                Some(false) => {
                    disabled.get_or_insert((project, false));
                }
                None => {}
            }
        }
        disabled
    }

    async fn project_state(&self, project: &str) -> Option<bool> {
        let permissions = self
            .project_permissions(project, &[USE_PROJECT, ENABLE_SERVICE])
            .await
            .ok()?;
        let permissions = permissions["permissions"].as_array()?;
        if !permissions
            .iter()
            .any(|permission| permission == USE_PROJECT)
        {
            return None;
        }
        let service = self.request(&colab_service(project), None).await.ok()?;
        match service["state"].as_str()? {
            "ENABLED" => Some(true),
            "DISABLED"
                if permissions
                    .iter()
                    .any(|permission| permission == ENABLE_SERVICE) =>
            {
                Some(false)
            }
            _ => None,
        }
    }

    async fn project_permissions(
        &self,
        project: &str,
        permissions: &[&str],
    ) -> Result<Value, ColabError> {
        self.request(
            &format!("{RESOURCE_MANAGER}/v1/projects/{project}:testIamPermissions"),
            Some(json!({"permissions": permissions}).to_string()),
        )
        .await
    }

    async fn create_project(&self, project: &str) -> Result<(), ColabError> {
        let bytes = project.as_bytes();
        if !(6..=30).contains(&bytes.len())
            || !bytes[0].is_ascii_lowercase()
            || bytes[bytes.len() - 1] == b'-'
            || !bytes
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        {
            return Err(ColabError::Bad(
                "Enter a valid Google Cloud project ID.".into(),
            ));
        }
        let root = format!("{RESOURCE_MANAGER}/v3");
        let operation = self
            .request(
                &format!("{root}/projects"),
                Some(
                    json!({
                        "projectId": project,
                        "displayName": "Manarouter Colab",
                        "labels": {"managed-by": PROJECT_LABEL},
                    })
                    .to_string(),
                ),
            )
            .await?;
        let response = self.wait_for_operation(
            &root, operation,
            "Google Cloud could not create the project. Check your project creation permissions and quota in Google Cloud Console.",
        ).await?;
        if response["projectId"] != project {
            return Err(ColabError::Upstream(
                502,
                "Google Cloud did not confirm the requested project ID.".into(),
            ));
        }
        Ok(())
    }

    async fn enable_colab(&self, project: &str) -> Result<(), ColabError> {
        let permission = self.project_permissions(project, &[USE_PROJECT]).await?;
        if !permission["permissions"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == USE_PROJECT))
        {
            return Err(ColabError::QuotaProjectDenied {
                project: project.to_owned(),
            });
        }

        if self.request(&colab_service(project), None).await?["state"] == "ENABLED" {
            return Ok(());
        }
        self.activate_service(project).await
    }

    async fn activate_service(&self, project: &str) -> Result<(), ColabError> {
        let operation = self
            .request(
                &format!("{}:enable", colab_service(project)),
                Some(String::new()),
            )
            .await?;
        self.wait_for_operation(
            SERVICE_USAGE, operation,
            "Google Cloud could not enable the Colab API. Check the project's permissions in Google Cloud Console.",
        ).await?;
        Ok(())
    }

    async fn wait_for_operation(
        &self,
        root: &str,
        mut operation: Value,
        failure: &str,
    ) -> Result<Value, ColabError> {
        while operation["done"] != true {
            let name = operation["name"]
                .as_str()
                .and_then(|name| name.strip_prefix("operations/"))
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
                        && *name != "."
                        && *name != ".."
                })
                .ok_or_else(|| {
                    ColabError::Upstream(
                        502,
                        "Google Cloud did not return a valid setup operation.".into(),
                    )
                })?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            operation = self
                .request(&format!("{root}/operations/{name}"), None)
                .await?;
        }
        if operation["error"].is_object() {
            return Err(ColabError::Upstream(502, failure.into()));
        }
        Ok(operation["response"].take())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use mr_core::{error::Result, oauth::flow::HttpReply, secret::Vault};

    use super::*;
    use crate::colab_api::{read_grant_document, ColabGrantDocument, COLAB_CREDENTIAL_ID};

    const PROJECT: &str = "fixture-cloud";
    const SEARCH_URL: &str =
        "https://cloudresourcemanager.googleapis.com/v3/projects:search?pageSize=100";
    const READY_PERMISSIONS_URL: &str =
        "https://cloudresourcemanager.googleapis.com/v1/projects/fixture-ready:testIamPermissions";
    const READY_SERVICE_URL: &str =
        "https://serviceusage.googleapis.com/v1/projects/fixture-ready/services/colaboratory.googleapis.com";
    const CREATE_URL: &str = "https://cloudresourcemanager.googleapis.com/v3/projects";
    const CREATE_OPERATION_URL: &str =
        "https://cloudresourcemanager.googleapis.com/v3/operations/pc.fixture";

    const PERMISSIONS_URL: &str =
        "https://cloudresourcemanager.googleapis.com/v1/projects/fixture-cloud:testIamPermissions";
    const SERVICE_URL: &str =
        "https://serviceusage.googleapis.com/v1/projects/fixture-cloud/services/colaboratory.googleapis.com";
    const ENABLE_URL: &str =
        "https://serviceusage.googleapis.com/v1/projects/fixture-cloud/services/colaboratory.googleapis.com:enable";
    const OPERATION_URL: &str = "https://serviceusage.googleapis.com/v1/operations/fixture";

    struct Replies(Mutex<VecDeque<(&'static str, &'static str, Value)>>);

    impl Replies {
        fn new(script: impl IntoIterator<Item = (&'static str, &'static str, Value)>) -> Self {
            Self(Mutex::new(script.into_iter().collect()))
        }

        fn reply(&self, method: &str, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
            assert_eq!(headers, &[("authorization", "Bearer fixture-access")]);
            let (expected_method, expected_url, body) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected Cloud call");
            assert_eq!((method, url), (expected_method, expected_url));
            Ok(HttpReply {
                status: 200,
                body: body.to_string(),
                content_type: None,
                headers: Vec::new(),
                redirected: false,
            })
        }
    }

    #[async_trait::async_trait]
    impl OAuthHttp for Replies {
        async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
            self.reply("GET", url, headers)
        }

        async fn head(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
            self.reply("HEAD", url, headers)
        }

        async fn post_json(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            body: String,
        ) -> Result<HttpReply> {
            if url.ends_with(":testIamPermissions") {
                let body = serde_json::from_str::<Value>(&body).unwrap();
                assert_eq!(body["permissions"][0], USE_PROJECT);
                if url == READY_PERMISSIONS_URL {
                    assert_eq!(body["permissions"][1], ENABLE_SERVICE);
                }
            } else if url == CREATE_URL {
                assert_eq!(
                    serde_json::from_str::<Value>(&body).unwrap(),
                    json!({"projectId": PROJECT, "displayName": "Manarouter Colab", "labels": {"managed-by": PROJECT_LABEL}})
                );
            } else {
                assert!(body.is_empty());
            }
            self.reply("POST", url, headers)
        }

        async fn post_form(
            &self,
            _: &str,
            _: &[(&str, &str)],
            _: &[(&str, &str)],
        ) -> Result<HttpReply> {
            panic!("Cloud setup does not use a form request")
        }
    }

    async fn fixture() -> (tempfile::TempDir, ColabState) {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(tokio::sync::Mutex::new(Vault::open(dir.path()).unwrap()));
        let mut state = ColabState::with_vault_resolver(vault.clone());
        state.vault = Some(vault);
        state
            .store_grant(&ColabGrantDocument {
                access_token: Some("fixture-access".into()),
                refresh_token: Some("fixture-refresh".into()),
                quota_project: Some("fixture-original".into()),
                scopes: vec![CLOUD_SCOPE.into(), super::super::COLAB_SCOPE_FULL.into()],
                ..Default::default()
            })
            .await
            .unwrap();
        (dir, state)
    }

    async fn automatic_fixture() -> (tempfile::TempDir, ColabState) {
        let (dir, state) = fixture().await;
        let mut grant = read_grant_document(state.vault.as_ref().unwrap(), COLAB_CREDENTIAL_ID)
            .await
            .unwrap();
        grant.quota_project = None;
        grant.automatic_project = Some(PROJECT.into());
        state.store_grant(&grant).await.unwrap();
        (dir, state)
    }

    #[tokio::test]
    async fn automatic_selection_prefers_an_already_enabled_project() {
        let (_dir, state) = automatic_fixture().await;
        let replies = Replies::new([
            (
                "GET",
                SEARCH_URL,
                json!({"projects": [
                    {"projectId": "fixture-ready", "state": "ACTIVE"},
                    {"projectId": PROJECT, "state": "ACTIVE"},
                ]}),
            ),
            (
                "POST",
                PERMISSIONS_URL,
                json!({"permissions": [USE_PROJECT, ENABLE_SERVICE]}),
            ),
            ("GET", SERVICE_URL, json!({"state": "DISABLED"})),
            (
                "POST",
                READY_PERMISSIONS_URL,
                json!({"permissions": [USE_PROJECT]}),
            ),
            ("GET", READY_SERVICE_URL, json!({"state": "ENABLED"})),
        ]);
        let response = select_project(&state, &replies, PROJECT).await.unwrap();
        assert_eq!(response["quota_project"], "fixture-ready");
        assert!(replies.0.lock().unwrap().is_empty());
        let grant = read_grant_document(state.vault.as_ref().unwrap(), COLAB_CREDENTIAL_ID)
            .await
            .unwrap();
        assert_eq!(grant.quota_project(), "fixture-ready");
    }

    #[tokio::test]
    async fn automatic_selection_activates_a_usable_project_when_needed() {
        let (_dir, state) = automatic_fixture().await;
        let replies = Replies::new([
            (
                "GET",
                SEARCH_URL,
                json!({"projects": [{"projectId": PROJECT, "state": "ACTIVE"}]}),
            ),
            (
                "POST",
                PERMISSIONS_URL,
                json!({"permissions": [USE_PROJECT, ENABLE_SERVICE]}),
            ),
            ("GET", SERVICE_URL, json!({"state": "DISABLED"})),
            ("POST", ENABLE_URL, json!({"done": true, "response": {}})),
        ]);
        let response = select_project(&state, &replies, PROJECT).await.unwrap();
        assert_eq!(response["quota_project"], PROJECT);
        assert!(replies.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn projects_without_access_are_not_treated_as_an_empty_account() {
        let (_dir, state) = automatic_fixture().await;
        let replies = Replies::new([
            (
                "GET",
                SEARCH_URL,
                json!({"projects": [{"projectId": PROJECT, "state": "ACTIVE"}]}),
            ),
            ("POST", PERMISSIONS_URL, json!({})),
        ]);
        let response = select_project(&state, &replies, PROJECT).await.unwrap();
        assert_eq!(response["no_projects"], false);
        assert!(response["quota_project"].is_null());
        assert!(replies.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn automatic_setup_rejects_a_different_sign_in_before_dialing_google() {
        let (_dir, state) = fixture().await;
        let replies = Replies::new([]);
        assert!(matches!(
            configure(&state, &replies, PROJECT, true).await,
            Err(ColabError::Bad(_))
        ));
    }

    #[tokio::test]
    async fn creating_waits_for_the_requested_project() {
        let (_dir, state) = fixture().await;
        let replies = Replies::new([
            ("POST", CREATE_URL, json!({"name": "operations/pc.fixture"})),
            (
                "GET",
                CREATE_OPERATION_URL,
                json!({"done": true, "response": {"projectId": PROJECT}}),
            ),
        ]);
        let grant = cloud_grant(&state).await.unwrap();
        let cloud = Cloud::new(&replies, &grant);
        assert!(matches!(
            cloud.create_project("../other").await,
            Err(ColabError::Bad(_))
        ));
        cloud.create_project(PROJECT).await.unwrap();
        assert!(replies.0.lock().unwrap().is_empty());
        // Activation will apply the new project only once Google enables the API.
        let saved = read_grant_document(state.vault.as_ref().unwrap(), COLAB_CREDENTIAL_ID)
            .await
            .unwrap();
        assert_eq!(saved.quota_project(), "fixture-original");
    }

    #[tokio::test]
    async fn enabling_waits_for_google_and_preserves_the_grant() {
        let (_dir, state) = fixture().await;
        let replies = Replies::new([
            (
                "POST",
                PERMISSIONS_URL,
                json!({"permissions": [USE_PROJECT]}),
            ),
            ("GET", SERVICE_URL, json!({"state": "DISABLED"})),
            ("POST", ENABLE_URL, json!({"name": "operations/fixture"})),
            ("GET", OPERATION_URL, json!({"done": true, "response": {}})),
        ]);
        configure(&state, &replies, PROJECT, false).await.unwrap();
        assert!(replies.0.lock().unwrap().is_empty());
        let grant = read_grant_document(state.vault.as_ref().unwrap(), COLAB_CREDENTIAL_ID)
            .await
            .unwrap();
        assert_eq!(grant.quota_project(), PROJECT);
        assert_eq!(grant.access_token.as_deref(), Some("fixture-access"));
        assert_eq!(grant.refresh_token.as_deref(), Some("fixture-refresh"));
    }

    #[tokio::test]
    async fn setup_reuses_enabled_projects_and_preserves_the_previous_project_on_denial() {
        let (_dir, state) = fixture().await;
        let refused = Replies::new([("POST", PERMISSIONS_URL, json!({}))]);
        assert!(matches!(
            configure(&state, &refused, PROJECT, false).await,
            Err(ColabError::QuotaProjectDenied { .. })
        ));
        let saved = || read_grant_document(state.vault.as_ref().unwrap(), COLAB_CREDENTIAL_ID);
        assert_eq!(saved().await.unwrap().quota_project(), "fixture-original");

        let ready = Replies::new([
            (
                "POST",
                PERMISSIONS_URL,
                json!({"permissions": [USE_PROJECT]}),
            ),
            ("GET", SERVICE_URL, json!({"state": "ENABLED"})),
        ]);
        configure(&state, &ready, PROJECT, false).await.unwrap();
        assert!(ready.0.lock().unwrap().is_empty());
        assert_eq!(saved().await.unwrap().quota_project(), PROJECT);
    }
}
