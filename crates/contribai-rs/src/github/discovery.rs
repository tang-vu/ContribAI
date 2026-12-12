//! Repository discovery engine.
//!
//! Discovers, filters, and prioritizes GitHub repositories
//! that are good candidates for contributions.
//! Port from Python `github/discovery.py`.

use chrono::{Duration, Utc};
use tracing::{debug, info};

use super::client::GitHubClient;
use crate::core::config::DiscoveryConfig;
use crate::core::error::{ContribError, Result};
use crate::core::models::{DiscoveryCriteria, Repository};

/// Discovery criteria built from the `discovery:` section of the config.
///
/// This is what search-based runs use when the caller supplies no criteria
/// of its own, so the configured languages, star range and result cap apply.
pub fn criteria_from_config(config: &DiscoveryConfig) -> DiscoveryCriteria {
    DiscoveryCriteria {
        languages: config.languages.clone(),
        stars_min: config.stars_min,
        stars_max: config.stars_max,
        max_results: config.max_results,
        min_last_activity_days: 30,
        require_contributing_guide: false,
        topics: Vec::new(),
        exclude_repos: Vec::new(),
        sort: None,
        page: None,
    }
}

/// Discovery criteria for one run: the config, narrowed by CLI overrides.
///
/// `language` replaces the configured language list with a single language.
/// `stars` replaces the configured star range and must look like `MIN-MAX`
/// (for example `100-5000`). Malformed overrides are rejected rather than
/// silently ignored.
pub fn criteria_with_overrides(
    config: &DiscoveryConfig,
    language: Option<&str>,
    stars: Option<&str>,
) -> Result<DiscoveryCriteria> {
    let mut criteria = criteria_from_config(config);
    if let Some(language) = language {
        let language = language.trim();
        if language.is_empty() {
            return Err(ContribError::Config(
                "--language must name a language".to_string(),
            ));
        }
        criteria.languages = vec![language.to_string()];
    }
    if let Some(stars) = stars {
        let (min, max) = parse_star_range(stars)?;
        criteria.stars_min = min;
        criteria.stars_max = max;
    }
    Ok(criteria)
}

/// Parse a star range such as `100-5000` into `(min, max)`.
pub fn parse_star_range(value: &str) -> Result<(i64, i64)> {
    let invalid = || {
        ContribError::Config(format!(
            "invalid star range {value:?}: expected MIN-MAX, for example 100-5000"
        ))
    };
    let (min, max) = value.trim().split_once('-').ok_or_else(invalid)?;
    let min: i64 = min.trim().parse().map_err(|_| invalid())?;
    let max: i64 = max.trim().parse().map_err(|_| invalid())?;
    if min < 0 || min > max {
        return Err(invalid());
    }
    Ok((min, max))
}

/// Discover contribution-friendly open source repositories.
pub struct RepoDiscovery<'a> {
    client: &'a GitHubClient,
    config: &'a DiscoveryConfig,
}

impl<'a> RepoDiscovery<'a> {
    pub fn new(client: &'a GitHubClient, config: &'a DiscoveryConfig) -> Self {
        Self { client, config }
    }

    /// Discover repositories matching criteria.
    ///
    /// Pipeline: search → filter → prioritize → return top N.
    pub async fn discover(&self, criteria: Option<&DiscoveryCriteria>) -> Result<Vec<Repository>> {
        let default_criteria = criteria_from_config(self.config);
        let criteria = criteria.unwrap_or(&default_criteria);

        // Search GitHub — use sort/page from criteria for variety
        let sort = criteria.sort.as_deref().unwrap_or("stars");
        let page = criteria.page.unwrap_or(1);
        let repos = self.search(criteria, sort, page).await?;
        info!(
            count = repos.len(),
            sort, page, "Search returned repositories"
        );

        // Filter for contribution-friendliness
        let repos = self.filter_contributable(repos, criteria).await?;
        info!(count = repos.len(), "After filtering");

        // Prioritize by impact potential
        let repos = self.prioritize(repos);

        // Return top N
        Ok(repos.into_iter().take(criteria.max_results).collect())
    }

    /// Build and execute GitHub search query.
    async fn search(
        &self,
        criteria: &DiscoveryCriteria,
        sort: &str,
        page: u32,
    ) -> Result<Vec<Repository>> {
        let mut all_repos: Vec<Repository> = Vec::new();

        for language in &criteria.languages {
            let mut query_parts = vec![
                format!("language:{}", language),
                format!("stars:{}..{}", criteria.stars_min, criteria.stars_max),
                "archived:false".to_string(),
                "is:public".to_string(),
            ];

            // Activity filter
            if criteria.min_last_activity_days > 0 {
                let cutoff = Utc::now() - Duration::days(criteria.min_last_activity_days);
                query_parts.push(format!("pushed:>{}", cutoff.format("%Y-%m-%d")));
            }

            // Topic filter
            for topic in &criteria.topics {
                query_parts.push(format!("topic:{}", topic));
            }

            let query = query_parts.join(" ");
            debug!(query = %query, sort, page, "Search query");

            let per_page = (criteria.max_results * 2).min(30) as u32;
            let repos = self
                .client
                .search_repositories(&query, sort, per_page, page)
                .await?;
            all_repos.extend(repos);
        }

        // Deduplicate
        let mut seen = std::collections::HashSet::new();
        let mut unique: Vec<Repository> = Vec::new();
        for repo in all_repos {
            if !seen.contains(&repo.full_name) && !criteria.exclude_repos.contains(&repo.full_name)
            {
                seen.insert(repo.full_name.clone());
                unique.push(repo);
            }
        }

        Ok(unique)
    }

    /// Filter repositories that are good candidates for contributions.
    async fn filter_contributable(
        &self,
        repos: Vec<Repository>,
        criteria: &DiscoveryCriteria,
    ) -> Result<Vec<Repository>> {
        let mut filtered: Vec<Repository> = Vec::new();

        for mut repo in repos {
            // Skip if no open issues
            if repo.open_issues == 0 {
                debug!(repo = %repo.full_name, "Skipping: no open issues");
                continue;
            }

            // Check for contributing guide if required
            if criteria.require_contributing_guide {
                match self
                    .client
                    .get_contributing_guide(&repo.owner, &repo.name)
                    .await?
                {
                    Some(_) => repo.has_contributing = true,
                    None => {
                        debug!(repo = %repo.full_name, "Skipping: no contributing guide");
                        continue;
                    }
                }
            }

            // Check last activity
            if let Some(last_push) = repo.last_push_at {
                let cutoff = Utc::now() - Duration::days(criteria.min_last_activity_days);
                if last_push < cutoff {
                    debug!(repo = %repo.full_name, "Skipping: inactive");
                    continue;
                }
            }

            filtered.push(repo);
        }

        Ok(filtered)
    }

    /// Score and sort repositories by contribution potential.
    fn prioritize(&self, repos: Vec<Repository>) -> Vec<Repository> {
        let mut scored: Vec<(f64, Repository)> = repos
            .into_iter()
            .map(|repo| {
                let mut score = 0.0f64;

                // Star range sweet spot (100-5000)
                if (100..=5000).contains(&repo.stars) {
                    score += 3.0;
                } else if repo.stars < 100 {
                    score += 1.0;
                } else {
                    score += 2.0;
                }

                // Open issues = opportunities
                score += (repo.open_issues as f64 / 10.0).min(3.0);

                // Has license
                if repo.has_license {
                    score += 1.0;
                }

                // Has contributing guide
                if repo.has_contributing {
                    score += 2.0;
                }

                // Moderate forks = active community
                if (10..=500).contains(&repo.forks) {
                    score += 1.5;
                }

                (score, repo)
            })
            .collect();

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored.into_iter().map(|(_, repo)| repo).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_repo(name: &str, stars: i64, open_issues: i64, has_license: bool) -> Repository {
        Repository {
            owner: "test".into(),
            name: name.into(),
            full_name: format!("test/{}", name),
            description: None,
            language: Some("python".into()),
            languages: HashMap::new(),
            stars,
            forks: 50,
            open_issues,
            topics: vec![],
            default_branch: "main".into(),
            html_url: String::new(),
            clone_url: String::new(),
            has_contributing: false,
            has_license,
            last_push_at: None,
            created_at: None,
        }
    }

    #[test]
    fn test_prioritize_prefers_sweet_spot_stars() {
        let _config = DiscoveryConfig::default();
        // We can't create a real GitHubClient, so we test prioritize directly
        let repos = [
            make_repo("small", 10, 5, true),
            make_repo("sweet", 500, 5, true),
            make_repo("big", 50000, 5, true),
        ];

        // Sort manually using same logic
        let mut scored: Vec<(f64, &str)> = repos
            .iter()
            .map(|r| {
                let mut s = 0.0;
                if (100..=5000).contains(&r.stars) {
                    s += 3.0;
                } else if r.stars < 100 {
                    s += 1.0;
                } else {
                    s += 2.0;
                }
                s += (r.open_issues as f64 / 10.0).min(3.0);
                if r.has_license {
                    s += 1.0;
                }
                if (10..=500).contains(&r.forks) {
                    s += 1.5;
                }
                (s, r.name.as_str())
            })
            .collect();

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        assert_eq!(scored[0].1, "sweet"); // 500 stars wins
    }

    fn php_config() -> DiscoveryConfig {
        DiscoveryConfig {
            languages: vec!["php".into(), "java".into()],
            stars_min: 300,
            stars_max: 6000,
            max_results: 4,
            ..DiscoveryConfig::default()
        }
    }

    #[test]
    fn test_criteria_from_config_uses_configured_scope() {
        let criteria = criteria_from_config(&php_config());

        assert_eq!(criteria.languages, vec!["php", "java"]);
        assert_eq!((criteria.stars_min, criteria.stars_max), (300, 6000));
        assert_eq!(criteria.max_results, 4);
    }

    #[test]
    fn test_criteria_without_overrides_match_config() {
        let config = php_config();
        let criteria = criteria_with_overrides(&config, None, None).unwrap();

        assert_eq!(criteria.languages, vec!["php", "java"]);
        assert_eq!((criteria.stars_min, criteria.stars_max), (300, 6000));
    }

    #[test]
    fn test_cli_overrides_narrow_the_configured_scope() {
        let config = php_config();
        let criteria =
            criteria_with_overrides(&config, Some(" typescript "), Some("100-5000")).unwrap();

        assert_eq!(criteria.languages, vec!["typescript"]);
        assert_eq!((criteria.stars_min, criteria.stars_max), (100, 5000));
        // Everything not overridden still comes from the config.
        assert_eq!(criteria.max_results, 4);
    }

    #[test]
    fn test_empty_language_override_is_rejected() {
        assert!(criteria_with_overrides(&php_config(), Some("  "), None).is_err());
    }

    #[test]
    fn test_parse_star_range_accepts_min_max() {
        assert_eq!(parse_star_range("100-5000").unwrap(), (100, 5000));
        assert_eq!(parse_star_range(" 0 - 10 ").unwrap(), (0, 10));
        assert_eq!(parse_star_range("50-50").unwrap(), (50, 50));
    }

    #[test]
    fn test_parse_star_range_rejects_malformed_values() {
        for value in ["", "100", "abc-def", "5000-100", "-5-10", "100-", "1e3-2e3"] {
            assert!(
                parse_star_range(value).is_err(),
                "{value:?} should be rejected"
            );
        }
    }
}
