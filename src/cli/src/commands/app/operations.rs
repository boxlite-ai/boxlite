//! Private HTTP operations from openapi/apps.openapi.yaml.
use super::Api;
use anyhow::Result;
use reqwest::{Method, RequestBuilder};

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct Plan {
    pub(super) latest_version: u64,
    pub(super) stale: bool,
    pub(super) changes: Vec<serde_json::Value>,
    pub(super) errors: Vec<serde_json::Value>,
    pub(super) warnings: Vec<serde_json::Value>,
    #[serde(flatten)]
    pub(super) extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct Deployment {
    pub(super) number: u64,
    pub(super) kind: String,
    pub(super) status: String,
    #[serde(flatten)]
    pub(super) extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct Variable {
    pub(super) name: String,
    pub(super) value: Option<String>,
    pub(super) source: String,
    pub(super) secret: bool,
    pub(super) resolved: bool,
    #[serde(flatten)]
    pub(super) extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum VariableChange {
    SetVariable {
        name: String,
        value: String,
    },
    AddSecret {
        name: String,
        value: String,
    },
    RemoveVariable {
        name: String,
    },
    RemoveSecret {
        name: String,
    },
    ReferenceSecret {
        name: String,
        from: String,
    },
    ImportVariables {
        values: std::collections::BTreeMap<String, String>,
    },
}

impl Api {
    pub(super) fn list_apps(&self) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps"])
    }

    pub(super) fn create_app(&self) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps"])
    }

    pub(super) fn get_app(&self, app: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app])
    }

    pub(super) fn delete_app(&self, app: &str) -> Result<RequestBuilder> {
        self.request(Method::DELETE, &["apps", app])
    }

    pub(super) fn list_deleted_apps(&self) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", "deleted"])
    }

    pub(super) fn restore_app(&self, name: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", "deleted", name, "restore"])
    }

    pub(super) fn purge_app(&self, name: &str) -> Result<RequestBuilder> {
        self.request(Method::DELETE, &["apps", "deleted", name])
    }

    pub(super) fn create_upload(&self, app: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "uploads"])
    }

    pub(super) fn put_upload_file(&self, app: &str, id: &str, sha: &str) -> Result<RequestBuilder> {
        self.request(Method::PUT, &["apps", app, "uploads", id, "files", sha])
    }

    pub(super) fn complete_upload(&self, app: &str, id: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "uploads", id, "complete"])
    }

    pub(super) fn get_environment(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env])
    }

    pub(super) fn delete_environment(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::DELETE, &["apps", app, "envs", env])
    }

    pub(super) fn plan_deployment(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "envs", env, "plan"])
    }

    pub(super) fn submit_deployment(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "envs", env, "deployments"])
    }

    pub(super) fn list_deployments(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "deployments"])
    }

    pub(super) fn get_deployment(&self, app: &str, env: &str, n: u64) -> Result<RequestBuilder> {
        self.request(
            Method::GET,
            &["apps", app, "envs", env, "deployments", &n.to_string()],
        )
    }

    pub(super) fn follow_deployment(&self, app: &str, env: &str, n: u64) -> Result<RequestBuilder> {
        self.request(
            Method::GET,
            &[
                "apps",
                app,
                "envs",
                env,
                "deployments",
                &n.to_string(),
                "events",
            ],
        )
    }

    pub(super) fn get_logs(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "logs"])
    }

    pub(super) fn search_logs(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "logs", "search"])
    }

    pub(super) fn list_variables(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "vars"])
    }

    pub(super) fn update_variables(&self, app: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "actions"])
    }

    pub(super) fn set_secret(&self, app: &str, name: &str) -> Result<RequestBuilder> {
        self.request(Method::PUT, &["apps", app, "secrets", name])
    }

    pub(super) fn get_database(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "db"])
    }

    pub(super) fn connect_database(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "db", "connect"])
    }

    pub(super) fn get_dev_environment(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "dev-env"])
    }

    pub(super) fn create_open_ticket(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "envs", env, "open-ticket"])
    }

    pub(super) fn create_test_session(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(
            Method::POST,
            &["apps", app, "envs", env, "auth", "test-sessions"],
        )
    }

    pub(super) fn get_app_view(&self, app: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "view"])
    }

    pub(super) fn get_environment_spec(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "spec"])
    }

    pub(super) fn list_services(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "services"])
    }

    pub(super) fn get_environment_context(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "context"])
    }

    pub(super) fn get_deployment_source(
        &self,
        app: &str,
        env: &str,
        n: u64,
    ) -> Result<RequestBuilder> {
        self.request(
            Method::GET,
            &[
                "apps",
                app,
                "envs",
                env,
                "deployments",
                &n.to_string(),
                "source",
            ],
        )
    }

    pub(super) fn get_deployment_view(&self, app: &str, n: u64) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "deployments", &n.to_string()])
    }

    pub(super) fn get_dashboard_logs(&self, app: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "logs"])
    }

    pub(super) fn restore_database(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "envs", env, "db", "restore"])
    }

    pub(super) fn get_applied_migrations(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "db", "applied"])
    }

    pub(super) fn probe_environment(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::GET, &["apps", app, "envs", env, "probe"])
    }

    pub(super) fn run_sql(&self, app: &str, env: &str) -> Result<RequestBuilder> {
        self.request(Method::POST, &["apps", app, "envs", env, "db", "sql"])
    }
}
