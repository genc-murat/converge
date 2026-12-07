//! §8.3 concurrency: one semaphore per endpoint.
//!
//! A shared endpoint is one bottleneck, so its permit count is the **smallest**
//! `max_concurrency` among the enabled models behind it — one optimistic model cannot widen an
//! endpoint its neighbour shares — and the global `max_parallel_requests` caps every
//! endpoint again. There is no per-model semaphore: two models on the same endpoint wait on
//! the same permits.

use std::collections::BTreeMap;
use std::sync::Arc;

use converge_models::{ConvergeError, ModelConfig};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// §8.3: the semaphore size of every endpoint in use, `min(endpoint limit, global)`. A
/// disabled model neither opens an endpoint nor drags a limit down. Every limit is at least
/// one, because §10 rule 24 rejects a model with `max_concurrency = 0` instead of leaving a
/// permit-less semaphore to hang the first request.
pub fn endpoint_limits<'a>(
    models: impl IntoIterator<Item = &'a ModelConfig>,
    max_parallel_requests: usize,
) -> BTreeMap<&'a str, usize> {
    let mut limits: BTreeMap<&str, usize> = BTreeMap::new();
    for model in models {
        if !model.enabled {
            continue;
        }
        let limit = model.max_concurrency.min(max_parallel_requests);
        limits
            .entry(model.endpoint.as_str())
            .and_modify(|current| *current = (*current).min(limit))
            .or_insert(limit);
    }
    limits
}

/// §8.3: the permits one request holds — its endpoint's and the global one; dropping them
/// returns both slots.
#[derive(Debug)]
pub struct Permits {
    _endpoint: Option<OwnedSemaphorePermit>,
    _global: OwnedSemaphorePermit,
}

/// §8.3: one semaphore per endpoint plus the global cap, held for the length of a request.
#[derive(Debug)]
pub struct Limiter {
    global: Arc<Semaphore>,
    endpoints: BTreeMap<String, Arc<Semaphore>>,
}

impl Limiter {
    /// §8.3: a semaphore per endpoint of `models`, each `min(endpoint limit, global)`, and
    /// the global one over them. Every limit is at least one (rule 24 rejects zero).
    pub fn new<'a>(
        models: impl IntoIterator<Item = &'a ModelConfig>,
        max_parallel_requests: usize,
    ) -> Self {
        let global = max_parallel_requests.max(1);
        let endpoints = endpoint_limits(models, global)
            .into_iter()
            .map(|(endpoint, limit)| (endpoint.to_string(), Arc::new(Semaphore::new(limit))))
            .collect();
        Self {
            global: Arc::new(Semaphore::new(global)),
            endpoints,
        }
    }

    /// §8.3: waits for one of the endpoint's permits and one of the global ones. An endpoint
    /// no enabled model uses only takes a global permit.
    pub async fn acquire(self: &Arc<Self>, endpoint: &str) -> Result<Permits, ConvergeError> {
        let endpoint_permit = match self.endpoints.get(endpoint) {
            Some(semaphore) => Some(acquire(Arc::clone(semaphore)).await?),
            None => None,
        };
        Ok(Permits {
            _endpoint: endpoint_permit,
            _global: acquire(Arc::clone(&self.global)).await?,
        })
    }

    /// §8.3: the permits the endpoint has free right now.
    #[must_use]
    pub fn available(&self, endpoint: &str) -> usize {
        self.endpoints.get(endpoint).map_or_else(
            || self.global.available_permits(),
            |semaphore| semaphore.available_permits(),
        )
    }
}

async fn acquire(semaphore: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ConvergeError> {
    semaphore
        .acquire_owned()
        .await
        .map_err(|err| ConvergeError::Storage(format!("concurrency semaphore closed: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::{ProviderCapabilities, ProviderType};

    fn model(id: &str, endpoint: &str, max_concurrency: usize) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            name: String::new(),
            provider: ProviderType::OpenAiCompatible,
            endpoint: endpoint.to_string(),
            model_name: format!("{id}-model"),
            family: id.to_string(),
            context_window: 8192,
            enabled: true,
            capabilities: ProviderCapabilities::default(),
            max_concurrency,
            cost_per_1k_input_tokens: 0.0,
            cost_per_1k_output_tokens: 0.0,
            api_key_env: None,
        }
    }

    /// §14.1 test 20: two models on one endpoint take the smaller `max_concurrency`, another
    /// endpoint keeps its own, and a smaller global cap pulls every endpoint down.
    #[test]
    fn test20_a_shared_endpoint_takes_the_smallest_limit() {
        let models = [
            model("a", "http://x:8000/v1", 4),
            model("b", "http://x:8000/v1", 2),
            model("c", "http://y:8000/v1", 3),
        ];

        let limits = endpoint_limits(models.iter(), 8);
        assert_eq!(
            limits["http://x:8000/v1"], 2,
            "the shared endpoint is one bottleneck"
        );
        assert_eq!(limits["http://y:8000/v1"], 3);

        let capped = endpoint_limits(models.iter(), 1);
        assert!(capped.values().all(|limit| *limit == 1));
    }

    /// §8.3: only enabled models are counted — a disabled one opens no endpoint and does not
    /// lower the limit of the models that remain.
    #[test]
    fn a_disabled_model_is_neither_counted_nor_opening_an_endpoint() {
        let enabled = model("a", "http://x:8000/v1", 4);
        let mut disabled = model("b", "http://x:8000/v1", 1);
        disabled.enabled = false;
        let alone = model("c", "http://z:8000/v1", 2);

        let limits = endpoint_limits([&enabled, &disabled, &alone], 8);

        assert_eq!(limits.len(), 2, "the disabled model adds nothing");
        assert_eq!(limits["http://x:8000/v1"], 4);
        assert_eq!(limits["http://z:8000/v1"], 2);
    }

    /// §8.3: a shared endpoint hands out its smallest `max_concurrency` at a time, the global
    /// cap sits on top of every endpoint, and a finished request returns its permits.
    #[tokio::test]
    async fn a_shared_endpoint_limits_the_requests_in_flight() {
        let models = [
            model("a", "http://x:8000/v1", 1),
            model("b", "http://x:8000/v1", 4),
        ];
        let limiter = Arc::new(Limiter::new(models.iter(), 8));
        assert_eq!(limiter.available("http://x:8000/v1"), 1);

        let permits = limiter.acquire("http://x:8000/v1").await.unwrap();
        assert_eq!(limiter.available("http://x:8000/v1"), 0);
        drop(permits);
        assert_eq!(
            limiter.available("http://x:8000/v1"),
            1,
            "the slot comes back"
        );

        let global = Arc::new(Limiter::new(models.iter(), 1));
        let held = global.acquire("http://x:8000/v1").await.unwrap();
        assert_eq!(global.available("http://x:8000/v1"), 0);
        assert_eq!(
            global.available("http://unknown:1/v1"),
            0,
            "the global permit is taken too"
        );
        drop(held);
        assert_eq!(global.available("http://x:8000/v1"), 1);
    }
}
