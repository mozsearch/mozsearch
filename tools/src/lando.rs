//! Lando (lando.moz.tools), which lands Firefox's Phabricator stacks, each
//! landing job as one push: a landed push's job, found from one of its
//! commits' Phabricator revisions, for a landed stack's review's note of the
//! push (see `try_review::LandedPush`): the job's page, who asked for it,
//! when, and the revision's other jobs (ex: a landing which was backed out,
//! or one which failed).  By Lando's public API (unauthenticated GETs; see
//! its code on searchfox.org/lando, `src/lando/api/legacy/api/landing_jobs.py`):
//! - `/api/revision_landings/?revision_id=D123` has each revision's jobs'
//!   IDs and statuses;
//! - `/landing_jobs/{id}/` has a job's `commit_id` (the last commit it
//!   landed), `requester`, `created_at`, `updated_at` and `status`.
//! The config's `lando_url` says where it is (none: no lookups); a
//! `file://DIR` one reads `DIR/revision_landings-D123.json` and
//! `DIR/landing_jobs-{id}.json` (ex: tests' fixtures).  Each answer is kept a
//! while (`CACHE_TTL`), as reviews are rendered again.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A push's Lando landing job (see the module's doc): its ID and page, who
/// asked for it, when, and when it landed (its last update), and the
/// revision's other jobs (ID and status, ex: "LANDED", "FAILED"), oldest
/// first.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LandoLanding {
    pub job: u64,
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub requester: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub landed: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<(u64, String)>,
}

/// How long answers are kept, how many, and how many of a revision's landed
/// jobs are looked at (newest first) for the push's.
const CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const CACHE_ENTRIES: usize = 10_000;
const MAX_JOBS: usize = 4;

/// The landing job of the push whose commits are `revs` (oldest first), by
/// Phabricator revision `revision` (one of theirs), from Lando at `base`: the
/// revision's landed job whose last landed commit is one of `revs`.
pub async fn push_landing(base: &str, revision: u64, revs: &[String]) -> Option<LandoLanding> {
    let jobs = get(base, &format!("revision_landings-D{}", revision)).await?;
    let jobs: Vec<(u64, String)> = jobs[format!("D{}", revision)]
        .as_array()?
        .iter()
        .filter_map(|job| {
            Some((
                job["landing_job_id"].as_u64()?,
                job["landing_job_status"].as_str()?.to_string(),
            ))
        })
        .collect();
    let mut landed: Vec<u64> = jobs
        .iter()
        .filter(|(_, status)| status == "LANDED")
        .map(|(id, _)| *id)
        .collect();
    landed.sort_unstable_by(|a, b| b.cmp(a));
    for id in landed.into_iter().take(MAX_JOBS) {
        let Some(job) = get(base, &format!("landing_jobs-{}", id)).await else {
            continue;
        };
        let commit = job["commit_id"].as_str().unwrap_or_default();
        if commit.is_empty() || !revs.iter().any(|rev| rev == commit) {
            continue;
        }
        let text = |field: &str| job[field].as_str().unwrap_or_default().to_string();
        let mut others: Vec<(u64, String)> = jobs
            .iter()
            .filter(|(other, _)| *other != id)
            .cloned()
            .collect();
        others.sort_unstable();
        return Some(LandoLanding {
            job: id,
            url: match job["url"].as_str() {
                Some(url) if url.starts_with("https://") => url.to_string(),
                _ => format!("{}/landings/{}", base.trim_end_matches('/'), id),
            },
            requester: text("requester"),
            created: text("created_at"),
            landed: text("updated_at"),
            others,
        });
    }
    None
}

/// Lando's answer for `what` (`revision_landings-D123` or `landing_jobs-N`),
/// as it was in the last `CACHE_TTL`.
async fn get(base: &str, what: &str) -> Option<Value> {
    static CACHE: Mutex<Option<HashMap<(String, String), (Instant, Option<Value>)>>> =
        Mutex::new(None);
    let key = (base.to_string(), what.to_string());
    if let Some(cache) = CACHE.lock().unwrap().as_ref()
        && let Some((at, answer)) = cache.get(&key)
        && at.elapsed() < CACHE_TTL
    {
        return answer.clone();
    }
    let answer = fetch(base, what).await;
    let mut cache = CACHE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    if cache.len() >= CACHE_ENTRIES {
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if cache.len() >= CACHE_ENTRIES {
            cache.clear();
        }
    }
    cache.insert(key, (Instant::now(), answer.clone()));
    answer
}

async fn fetch(base: &str, what: &str) -> Option<Value> {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

    let text = match base.strip_prefix("file://") {
        Some(dir) => {
            std::fs::read_to_string(format!("{}/{}.json", dir.trim_end_matches('/'), what)).ok()?
        }
        None => {
            let url = match what.split_once('-') {
                Some(("revision_landings", revision)) => format!(
                    "{}/api/revision_landings/?revision_id={}",
                    base.trim_end_matches('/'),
                    revision
                ),
                Some(("landing_jobs", id)) => {
                    format!("{}/landing_jobs/{}/", base.trim_end_matches('/'), id)
                }
                _ => return None,
            };
            // (Over HTTP/1.1: its CDN answers reqwest's HTTP/2 requests 406,
            // whatever their headers, as of 2026-12-16, though curl's are
            // fine.)
            let client = CLIENT.get_or_init(|| {
                reqwest::Client::builder()
                    .http1_only()
                    .user_agent(concat!("searchfox/", env!("CARGO_PKG_VERSION")))
                    .timeout(Duration::from_secs(5))
                    .build()
                    .expect("a reqwest client")
            });
            let response = client
                .get(url)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            response.text().await.ok()?
        }
    };
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_push_landing() {
        let dir = std::env::temp_dir().join(format!("lando-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // (D5 landed twice, the first one backed out, and failed once.)
        std::fs::write(
            dir.join("revision_landings-D5.json"),
            r#"{"D5": [{"landing_job_id": 10, "landing_job_status": "LANDED"},
                       {"landing_job_id": 11, "landing_job_status": "FAILED"},
                       {"landing_job_id": 12, "landing_job_status": "LANDED"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("landing_jobs-10.json"),
            r#"{"id": 10, "commit_id": "aaa", "status": "LANDED"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("landing_jobs-12.json"),
            r#"{"id": 12, "commit_id": "ccc", "status": "LANDED", "requester": "r@example.com",
                "created_at": "2026-12-12T12:40:21.486Z", "updated_at": "2026-12-12T12:43:34.521Z",
                "url": "https://lando.example.com/landings/12"}"#,
        )
        .unwrap();
        let base = format!("file://{}", dir.display());
        let revs = |revs: &[&str]| revs.iter().map(|r| r.to_string()).collect::<Vec<_>>();
        assert_eq!(
            push_landing(&base, 5, &revs(&["bbb", "ccc"])).await,
            Some(LandoLanding {
                job: 12,
                url: "https://lando.example.com/landings/12".to_string(),
                requester: "r@example.com".to_string(),
                created: "2026-12-12T12:40:21.486Z".to_string(),
                landed: "2026-12-12T12:43:34.521Z".to_string(),
                others: vec![(10, "LANDED".to_string()), (11, "FAILED".to_string())],
            })
        );
        // (The first landing's push, whose job has no URL.)
        let first = push_landing(&base, 5, &revs(&["aaa"])).await.unwrap();
        assert_eq!(
            (first.job, first.url.as_str()),
            (10, format!("{}/landings/10", base).as_str())
        );
        assert_eq!(push_landing(&base, 5, &revs(&["zzz"])).await, None);
        assert_eq!(push_landing(&base, 6, &revs(&["aaa"])).await, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
