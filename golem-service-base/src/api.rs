use crate::api_tags::ApiTags;
use golem_common::golem_version;
use golem_common::model::VersionInfo;
use golem_common::model::golem_issuer::GolemIssuer;
use golem_schema::Empty;
use poem_openapi::payload::Json;
use poem_openapi::*;

pub struct HealthcheckApi {
    golem_issuer: GolemIssuer,
}

impl HealthcheckApi {
    pub fn new(golem_issuer: GolemIssuer) -> Self {
        Self { golem_issuer }
    }
}

#[OpenApi(prefix_path = "/", tag = ApiTags::HealthCheck)]
impl HealthcheckApi {
    #[oai(path = "/healthcheck", method = "get", operation_id = "healthcheck")]
    async fn healthcheck(&self) -> Json<Empty> {
        Json(Empty {})
    }

    /// Get the software version and server ID
    ///
    /// The server ID is the installation's persisted Golem issuer. No credentials are required.
    #[oai(path = "/version", method = "get", operation_id = "version")]
    async fn version(&self) -> Json<VersionInfo> {
        Json(VersionInfo {
            version: golem_version().to_string(),
            server_id: self.golem_issuer.to_string(),
        })
    }
}
