//! Parallel cross-provider search aggregator with independent per-provider timeouts
//! and automatic cancellation of superseded searches.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dore_domain::{MusicProvider, ProviderError, ProviderKind, UnifiedTrack};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::dedup::{SearchHit, deduplicate_and_rank};

/// Filter tabs corresponding to `[Все]` / `[Яндекс Музыка]` / `[SoundCloud]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchScope {
    /// Query all registered providers in parallel.
    #[default]
    All,
    /// Query only a single provider.
    Only(ProviderKind),
}

impl SearchScope {
    /// Returns `true` if `provider` is included in this search scope.
    #[must_use]
    pub const fn includes(self, provider: ProviderKind) -> bool {
        match self {
            Self::All => true,
            Self::Only(target) => matches!(
                (target, provider),
                (ProviderKind::Yandex, ProviderKind::Yandex)
                    | (ProviderKind::SoundCloud, ProviderKind::SoundCloud)
            ),
        }
    }
}

/// Configuration for [`SearchAggregator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchConfig {
    /// Independent timeout budget per provider (architecture section 9: `2.5s`).
    pub per_provider_timeout: Duration,
    /// Maximum number of raw tracks requested from each provider.
    pub per_provider_limit: usize,
    /// Maximum number of ranked, deduplicated hits returned in [`SearchResponse`].
    pub max_results: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            per_provider_timeout: Duration::from_millis(2_500),
            per_provider_limit: 25,
            max_results: 40,
        }
    }
}

/// Outcome of querying an individual provider during a unified search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSearchStatus {
    /// Provider responded within its timeout budget.
    Ok {
        /// Number of raw tracks fetched from this provider prior to deduplication.
        fetched: usize,
    },
    /// Provider exceeded `per_provider_timeout` and was abandoned without blocking other results.
    TimedOut,
    /// Provider failed or was degraded (`CircuitOpen`, `Unauthorized`, `Network`, etc.).
    Degraded(ProviderError),
    /// Provider was skipped (empty query or excluded by [`SearchScope`]).
    Skipped,
}

/// Diagnostic summary for a single provider within a [`SearchResponse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSearchReport {
    /// Target provider.
    pub provider: ProviderKind,
    /// Completion outcome.
    pub status: ProviderSearchStatus,
    /// Wall-clock duration spent waiting for this provider.
    pub elapsed: Duration,
}

/// Aggregated, ranked, and deduplicated search results plus per-provider health diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResponse {
    /// Trimmed query that produced these results.
    pub query: String,
    /// Active provider scope filter.
    pub scope: SearchScope,
    /// Ranked and deduplicated hits.
    pub hits: Vec<SearchHit>,
    /// Per-provider status reports (allowing UI to show subtle partial-degradation badges).
    pub providers: Vec<ProviderSearchReport>,
}

/// Error returned when a search is cancelled by a newer query or caller token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchError {
    /// The search was superseded by a newer query or cancelled explicitly.
    Cancelled,
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("поиск отменён более новым запросом"),
        }
    }
}

impl std::error::Error for SearchError {}

/// Parallel unified search engine operating exclusively on [`MusicProvider`] trait objects.
pub struct SearchAggregator {
    providers: Vec<Arc<dyn MusicProvider>>,
    config: SearchConfig,
    active_search: Arc<Mutex<Option<CancellationToken>>>,
}

impl std::fmt::Debug for SearchAggregator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kinds: Vec<ProviderKind> = self.providers.iter().map(|p| p.kind()).collect();
        f.debug_struct("SearchAggregator")
            .field("providers", &kinds)
            .field("config", &self.config)
            .finish()
    }
}

impl SearchAggregator {
    /// Creates a new [`SearchAggregator`] over the supplied [`MusicProvider`] instances.
    #[must_use]
    pub fn new(providers: Vec<Arc<dyn MusicProvider>>, config: SearchConfig) -> Self {
        Self {
            providers,
            config,
            active_search: Arc::new(Mutex::new(None)),
        }
    }

    /// Cancels any currently running `search_latest` call (useful when the user clears the search box).
    pub fn cancel_active(&self) {
        let mut guard = match self.active_search.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(prev) = guard.take() {
            prev.cancel();
        }
    }

    /// Starts a new search while immediately cancelling any previously in-flight `search_latest` query.
    pub async fn search_latest(
        &self,
        query: &str,
        scope: SearchScope,
    ) -> Result<SearchResponse, SearchError> {
        let token = CancellationToken::new();
        {
            let mut guard = match self.active_search.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(prev) = guard.replace(token.clone()) {
                prev.cancel();
            }
        }

        self.search(query, scope, token).await
    }

    /// Executes a parallel search across all providers matching `scope` with independent timeouts,
    /// honouring external cancellation via `cancel`.
    pub async fn search(
        &self,
        query: &str,
        scope: SearchScope,
        cancel: CancellationToken,
    ) -> Result<SearchResponse, SearchError> {
        let trimmed = query.trim();
        if cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }

        if trimmed.is_empty() {
            let reports = self
                .providers
                .iter()
                .map(|p| ProviderSearchReport {
                    provider: p.kind(),
                    status: ProviderSearchStatus::Skipped,
                    elapsed: Duration::ZERO,
                })
                .collect();
            return Ok(SearchResponse {
                query: String::new(),
                scope,
                hits: Vec::new(),
                providers: reports,
            });
        }

        let mut join_set: JoinSet<(ProviderSearchReport, Vec<UnifiedTrack>)> = JoinSet::new();
        let mut reports: Vec<ProviderSearchReport> = Vec::with_capacity(self.providers.len());

        for provider in &self.providers {
            let kind = provider.kind();
            if !scope.includes(kind) {
                reports.push(ProviderSearchReport {
                    provider: kind,
                    status: ProviderSearchStatus::Skipped,
                    elapsed: Duration::ZERO,
                });
                continue;
            }

            let provider_ref = Arc::clone(provider);
            let query_owned = trimmed.to_owned();
            let limit = self.config.per_provider_limit;
            let timeout_budget = self.config.per_provider_timeout;
            let child_cancel = cancel.clone();

            join_set.spawn(async move {
                let started = Instant::now();
                let outcome = tokio::select! {
                    biased;
                    () = child_cancel.cancelled() => {
                        return (
                            ProviderSearchReport {
                                provider: kind,
                                status: ProviderSearchStatus::Skipped,
                                elapsed: started.elapsed(),
                            },
                            Vec::new(),
                        );
                    }
                    res = tokio::time::timeout(
                        timeout_budget,
                        provider_ref.search_tracks(&query_owned, limit),
                    ) => res,
                };

                let elapsed = started.elapsed();
                match outcome {
                    Ok(Ok(tracks)) => {
                        let fetched = tracks.len();
                        tracing::debug!(
                            provider = %kind,
                            fetched,
                            elapsed_ms = elapsed.as_millis(),
                            "provider search completed"
                        );
                        (
                            ProviderSearchReport {
                                provider: kind,
                                status: ProviderSearchStatus::Ok { fetched },
                                elapsed,
                            },
                            tracks,
                        )
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            provider = %kind,
                            error = %err,
                            elapsed_ms = elapsed.as_millis(),
                            "provider search failed; degrading gracefully"
                        );
                        (
                            ProviderSearchReport {
                                provider: kind,
                                status: ProviderSearchStatus::Degraded(err),
                                elapsed,
                            },
                            Vec::new(),
                        )
                    }
                    Err(_) => {
                        tracing::warn!(
                            provider = %kind,
                            timeout_ms = timeout_budget.as_millis(),
                            "provider search timed out; degrading gracefully"
                        );
                        (
                            ProviderSearchReport {
                                provider: kind,
                                status: ProviderSearchStatus::TimedOut,
                                elapsed,
                            },
                            Vec::new(),
                        )
                    }
                }
            });
        }

        let mut all_tracks: Vec<UnifiedTrack> = Vec::new();

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    join_set.abort_all();
                    return Err(SearchError::Cancelled);
                }
                next_res = join_set.join_next() => {
                    match next_res {
                        Some(Ok((report, tracks))) => {
                            reports.push(report);
                            all_tracks.extend(tracks);
                        }
                        Some(Err(join_err)) => {
                            tracing::error!(error = %join_err, "provider search task aborted unexpectedly");
                        }
                        None => break,
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }

        reports.sort_by_key(|r| r.provider);
        let hits = deduplicate_and_rank(trimmed, all_tracks, self.config.max_results);

        Ok(SearchResponse {
            query: trimmed.to_owned(),
            scope,
            hits,
            providers: reports,
        })
    }
}
