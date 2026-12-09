use crate::client::{ApiSurface, DwClient};
use crate::error::DwError;
use crate::types::models::{ModelListResponse, ModelResponse};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct OpenAiModelListResponse {
    data: Vec<OpenAiModelEntry>,
}

#[derive(Debug, Deserialize)]
struct OpenAiModelEntry {
    id: String,
}

impl DwClient {
    /// List available models, fetching all pages.
    ///
    /// Corresponds to `GET /admin/api/v1/models`, falling back to OpenAI-compatible
    /// `GET /v1/models` on [`ApiSurface::Ai`] when `/admin/api/v1/models` returns
    /// `403 Forbidden` (e.g. OIDC workload JWTs) or no platform key is configured.
    pub async fn list_models(&self) -> Result<Vec<ModelResponse>, DwError> {
        let mut all_models = Vec::new();
        let mut skip: i64 = 0;
        let limit: i64 = 100; // Max allowed by API

        loop {
            let page_result: Result<ModelListResponse, DwError> =
                match self.get(ApiSurface::Admin, "/admin/api/v1/models") {
                    Ok(req) => {
                        let req = req.query(&[("skip", skip), ("limit", limit)]);
                        self.send(req).await
                    }
                    Err(e) => Err(e),
                };

            let page = match page_result {
                Ok(page) => page,
                Err(DwError::Forbidden { .. } | DwError::MissingKey { .. })
                    if skip == 0 && self.has_inference_key() =>
                {
                    return self.list_openai_models().await;
                }
                Err(e) => return Err(e),
            };

            let page_len = page.data.len() as i64;
            all_models.extend(page.data);

            if page_len < limit || all_models.len() as i64 >= page.total_count {
                break;
            }
            skip += page_len;
        }

        Ok(all_models)
    }

    async fn list_openai_models(&self) -> Result<Vec<ModelResponse>, DwError> {
        let req = self.get(ApiSurface::Ai, "/v1/models")?;
        let resp: OpenAiModelListResponse = self.send(req).await?;
        Ok(resp
            .data
            .into_iter()
            .map(|entry| ModelResponse {
                id: entry.id.clone(),
                model_name: entry.id.clone(),
                alias: entry.id,
                description: None,
                model_type: None,
                capabilities: None,
                created_at: None,
                updated_at: None,
                hosted_on: None,
                requests_per_second: None,
                burst_size: None,
                capacity: None,
                batch_capacity: None,
            })
            .collect())
    }

    /// Get a specific model by UUID.
    ///
    /// Corresponds to `GET /admin/api/v1/models/{model_id}`.
    /// Requires a platform key.
    pub async fn get_model(&self, model_id: &str) -> Result<ModelResponse, DwError> {
        let req = self.get(
            ApiSurface::Admin,
            &format!("/admin/api/v1/models/{}", model_id),
        )?;
        self.send(req).await
    }

    /// Find a model by alias (case-insensitive).
    ///
    /// Fetches all models (including the `/v1/models` fallback when admin access
    /// is unavailable) and finds the one matching the alias.
    pub async fn find_model_by_alias(&self, alias: &str) -> Result<Option<ModelResponse>, DwError> {
        let models = self.list_models().await?;
        Ok(models
            .into_iter()
            .find(|m| m.alias.eq_ignore_ascii_case(alias)))
    }
}
