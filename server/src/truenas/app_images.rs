//! Newer images for custom apps, checked on demand (#60, "Search updates" on the apps page).
//!
//! TrueNAS finds image updates itself only once a day (`docker.state.periodic_check` → the
//! private `app.image.op.check_update`, middlewared TS-25.10.8), and the API can't start that
//! check. `app.outdated_docker_images` and `image_updates_available` only read its cache, and a
//! stopped app reports no images at all. So truelite checks itself, as TrueNAS does: for each
//! image of each custom app's compose file, does the registry's digest for that tag still match
//! one of the local image's `RepoDigests`?
//!
//! NAS reads, all APPS_READ, as the logged-in user:
//! - `app.query` filtered on `custom_app`, only `name` selected;
//! - `app.config [name]`: a custom app's config is its compose file (`services.*.image`);
//! - `app.image.query`, only `repo_tags` and `repo_digests` selected.
//!
//! The compose file is never changed. An app found with newer images is updated with
//! `app.pull_images {redeploy: true}` (already allowlisted), which pulls the same tags again.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};

use super::jobs::JobProgress;
use super::{Error, Session};
use crate::registry::{ImageRef, Registry};

/// The method name the browser calls. Not a TrueNAS method: the server runs it itself.
pub const CHECK_METHOD: &str = "truelite.check_app_images";

/// Registries asked at the same time.
const PARALLEL: usize = 4;
/// The whole check ends after this, NAS reads included: apps not read and images not checked by
/// then are reported as timed out; a list read not done by then fails the check.
const CHECK_MAX: Duration = Duration::from_secs(120);
/// Why an app or image wasn't checked before [`CHECK_MAX`].
const TOO_LONG: &str = "the check took too long";

/// The params of [`CHECK_METHOD`]: none.
pub fn check_param(params: &Value) -> Option<Value> {
    params
        .as_array()?
        .is_empty()
        .then(|| Value::Array(Vec::new()))
}

/// What became of one image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageStatus {
    /// The tag now points to another image.
    Update,
    /// The NAS has the image the tag points to.
    Current,
    /// The compose file pins a digest: nothing newer can come under it.
    Pinned,
    /// The NAS has no image under this tag (never pulled, or removed).
    NotPulled,
    /// Not checked; `reason` says why.
    Skipped,
    /// The registry gave no answer truelite can use; `reason` says why.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImageCheck {
    /// The compose service.
    pub service: String,
    /// The image as written in the compose file.
    pub image: String,
    pub status: ImageStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppImages {
    pub app: String,
    /// At least one image has [`ImageStatus::Update`].
    pub update: bool,
    /// Why the app's compose file couldn't be read; its images are then empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub images: Vec<ImageCheck>,
}

/// The answer of [`CHECK_METHOD`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckResult {
    pub apps: Vec<AppImages>,
}

/// Checks every custom app's images, calling `on_progress` after each registry answer.
///
/// # Errors
///
/// The NAS errors of the app list and image list reads ([`Error::Timeout`] when they end after
/// [`CHECK_MAX`]), and a lost link or session at any step. An app whose compose file can't be
/// read, or an image a registry can't answer for, is reported in the result instead.
pub async fn check(
    session: &Session,
    registry: &Registry,
    mut on_progress: impl FnMut(JobProgress),
) -> Result<CheckResult, Error> {
    let deadline = tokio::time::Instant::now() + CHECK_MAX;
    let apps = tokio::time::timeout_at(
        deadline,
        session.call(
            "app.query",
            json!([[["custom_app", "=", true]], {"select": ["name"]}]),
        ),
    )
    .await
    .map_err(|_| Error::Timeout)??;
    let mut names: Vec<String> = apps
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("name")?.as_str().map(str::to_owned))
        .collect();
    names.sort_unstable();
    let mut configs = Vec::with_capacity(names.len());
    for name in names {
        // Past the deadline the remaining apps aren't asked for at all.
        if tokio::time::Instant::now() >= deadline {
            configs.push((name, Err(TOO_LONG.to_owned())));
            continue;
        }
        let read = tokio::time::timeout_at(deadline, session.call("app.config", json!([name])));
        let config = match read.await {
            Ok(Ok(config)) => Ok(config),
            Ok(Err(e)) => {
                tracing::debug!(app = %name, error = %e, "cannot read compose file");
                Err(config_error(e)?)
            }
            Err(_) => Err(TOO_LONG.to_owned()),
        };
        configs.push((name, config));
    }
    let local = if configs.is_empty() {
        HashMap::new()
    } else {
        let images = tokio::time::timeout_at(
            deadline,
            session.call(
                "app.image.query",
                json!([[], {"select": ["repo_tags", "repo_digests"]}]),
            ),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        local_digests(&images)
    };
    let plan = Plan::new(configs, &local);

    let total = plan.remote.len();
    // Owned values: the futures live in a spawned task, which can't hold borrows of `plan`.
    let mut answers = futures_util::stream::iter(plan.remote.clone())
        .map(|(key, image)| {
            let registry = registry.clone();
            async move {
                let answer = tokio::time::timeout_at(deadline, registry.digest(&image)).await;
                let answer = match answer {
                    Ok(Ok(digest)) => Ok(digest),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err(TOO_LONG.to_owned()),
                };
                (key, answer)
            }
        })
        .buffer_unordered(PARALLEL);
    let mut remote = HashMap::with_capacity(total);
    while let Some((key, answer)) = answers.next().await {
        remote.insert(key, answer);
        let done = remote.len();
        on_progress(JobProgress {
            percent: u8::try_from(done * 100 / total).ok(),
            description: Some(progress_text(done, total)),
        });
    }
    Ok(plan.finish(&local, &remote))
}

/// Why one app's compose file couldn't be read, for its entry in the result; `Err` when the link
/// or the session is gone, which ends the whole check.
fn config_error(e: Error) -> Result<String, Error> {
    match e {
        Error::Closed
        | Error::LoggedOut
        | Error::Connect { .. }
        | Error::CertMismatch { .. }
        | Error::Auth(_) => Err(e),
        Error::Timeout => Ok("the NAS took too long to send its compose file".to_owned()),
        Error::Rpc(_) | Error::TooManyCalls | Error::Protocol(_) | Error::Decode(_) => {
            Ok("couldn't read its compose file".to_owned())
        }
    }
}

/// The progress line: `Checked 3 of 12 images`.
fn progress_text(done: usize, total: usize) -> String {
    let noun = if total == 1 { "image" } else { "images" };
    format!("Checked {done} of {total} {noun}")
}

/// `services.<name>.image` of a compose file, by service name. Services without an image
/// (build only) are left out.
fn compose_images(config: &Value) -> Vec<(String, String)> {
    let Some(services) = config.get("services").and_then(Value::as_object) else {
        return Vec::new();
    };
    services
        .iter()
        .filter_map(|(service, def)| {
            let image = def.get("image")?.as_str()?.trim();
            Some((service.clone(), image.to_owned()))
        })
        .collect()
}

/// Local image digests (`sha256:…`) by normalised tag (`registry/repo:tag`), from
/// `app.image.query`. A tag gets only the digests recorded for its own repository: an image
/// tagged in two registries has a different digest in each.
fn local_digests(images: &Value) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for image in images.as_array().into_iter().flatten() {
        let strings = |key: &str| {
            image
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        };
        // `repo@sha256:…`: the digest the image has in that repository only.
        let digests: Vec<(ImageRef, &str)> = strings("repo_digests")
            .filter_map(|d| {
                let (name, digest) = d.split_once('@')?;
                Some((ImageRef::parse(name)?, digest))
            })
            .collect();
        for tag in strings("repo_tags") {
            let Some(tagged) = ImageRef::parse(tag) else {
                continue;
            };
            let Some(key) = tagged.tagged() else {
                continue;
            };
            let same_repo = digests
                .iter()
                .filter(|(r, _)| r.registry == tagged.registry && r.repo == tagged.repo)
                .map(|(_, d)| (*d).to_owned());
            out.entry(key).or_default().extend(same_repo);
        }
    }
    out
}

/// One image before the registries answered.
enum Slot {
    Known(ImageStatus, Option<String>),
    /// Waits for the answer about this normalised tag.
    Remote(String),
}

/// An app before the registries answered: its images as `(service, image, slot)`.
struct PendingApp {
    app: String,
    error: Option<String>,
    images: Vec<(String, String, Slot)>,
}

/// The apps and what is left to ask the registries.
struct Plan {
    apps: Vec<PendingApp>,
    /// One request per normalised tag, however many apps use it.
    remote: Vec<(String, ImageRef)>,
}

impl Plan {
    fn new(
        configs: Vec<(String, Result<Value, String>)>,
        local: &HashMap<String, Vec<String>>,
    ) -> Self {
        let mut seen = HashSet::new();
        let mut remote = Vec::new();
        let apps = configs
            .into_iter()
            .map(|(app, config)| {
                let (error, images) = match config {
                    Ok(config) => (None, compose_images(&config)),
                    Err(e) => (Some(e), Vec::new()),
                };
                let slots = images
                    .into_iter()
                    .map(|(service, image)| {
                        let slot = classify(&image, local, &mut seen, &mut remote);
                        (service, image, slot)
                    })
                    .collect();
                PendingApp {
                    app,
                    error,
                    images: slots,
                }
            })
            .collect();
        Self { apps, remote }
    }

    fn finish(
        self,
        local: &HashMap<String, Vec<String>>,
        remote: &HashMap<String, Result<String, String>>,
    ) -> CheckResult {
        let apps = self
            .apps
            .into_iter()
            .map(|PendingApp { app, error, images }| {
                let images: Vec<ImageCheck> = images
                    .into_iter()
                    .map(|(service, image, slot)| {
                        let (status, reason) = match slot {
                            Slot::Known(status, reason) => (status, reason),
                            Slot::Remote(key) => match remote.get(&key) {
                                Some(Ok(digest)) => {
                                    let have = local.get(&key).is_some_and(|d| d.contains(digest));
                                    let status = if have {
                                        ImageStatus::Current
                                    } else {
                                        ImageStatus::Update
                                    };
                                    (status, None)
                                }
                                Some(Err(why)) => (ImageStatus::Failed, Some(why.clone())),
                                None => (ImageStatus::Failed, Some(TOO_LONG.to_owned())),
                            },
                        };
                        ImageCheck {
                            service,
                            image,
                            status,
                            reason,
                        }
                    })
                    .collect();
                AppImages {
                    update: images.iter().any(|i| i.status == ImageStatus::Update),
                    app,
                    error,
                    images,
                }
            })
            .collect();
        CheckResult { apps }
    }
}

/// What can be said about `image` without a registry, or the tag to ask about.
fn classify(
    image: &str,
    local: &HashMap<String, Vec<String>>,
    seen: &mut HashSet<String>,
    remote: &mut Vec<(String, ImageRef)>,
) -> Slot {
    let skipped = |why: &str| Slot::Known(ImageStatus::Skipped, Some(why.to_owned()));
    if image.contains('$') {
        return skipped("the image name uses a variable");
    }
    let Some(parsed) = ImageRef::parse(image) else {
        return skipped("not an image name truelite can read");
    };
    if parsed.digest.is_some() {
        return Slot::Known(ImageStatus::Pinned, None);
    }
    let Some(key) = parsed.tagged() else {
        return Slot::Known(ImageStatus::Pinned, None);
    };
    match local.get(&key) {
        None => Slot::Known(ImageStatus::NotPulled, None),
        Some(digests) if digests.is_empty() => {
            skipped("the image was built on the NAS, not pulled from a registry")
        }
        Some(_) => {
            if seen.insert(key.clone()) {
                remote.push((key.clone(), parsed));
            }
            Slot::Remote(key)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const D2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

    #[test]
    fn params_must_be_empty() {
        assert_eq!(check_param(&json!([])), Some(json!([])));
        for bad in [json!(["x"]), json!([{}]), json!({}), Value::Null] {
            assert_eq!(check_param(&bad), None, "{bad}");
        }
    }

    #[test]
    fn progress_counts_images() {
        assert_eq!(progress_text(1, 1), "Checked 1 of 1 image");
        assert_eq!(progress_text(3, 12), "Checked 3 of 12 images");
    }

    #[test]
    fn compose_images_skip_build_only_services() {
        let config = json!({"services": {
            "web": {"image": " nginx:1 "},
            "tool": {"build": "."},
            "odd": {"image": 3},
        }, "volumes": {}});
        assert_eq!(
            compose_images(&config),
            [("web".to_owned(), "nginx:1".to_owned())]
        );
        assert!(compose_images(&json!({})).is_empty());
        assert!(compose_images(&json!({"services": []})).is_empty());
    }

    #[test]
    fn local_digests_are_keyed_by_normalised_tag() {
        let images = json!([
            {"repo_tags": ["nginx:1", "ghcr.io/a/b:latest"], "repo_digests": [format!("nginx@{D1}")]},
            {"repo_tags": ["<none>:<none>"], "repo_digests": []},
            {"repo_tags": ["built:local"], "repo_digests": []},
        ]);
        let local = local_digests(&images);
        assert_eq!(local["registry-1.docker.io/library/nginx:1"], [D1]);
        // Retagged locally: no digest of its own repository, so never pulled from there.
        assert!(local["ghcr.io/a/b:latest"].is_empty());
        assert!(local["registry-1.docker.io/library/built:local"].is_empty());
        assert_eq!(local.len(), 3);
    }

    #[test]
    fn each_tag_gets_only_its_own_repository_digests() {
        let images = json!([{
            "repo_tags": ["nginx:1", "myreg.local/nginx:1"],
            "repo_digests": [format!("nginx@{D1}"), format!("myreg.local/nginx@{D2}")],
        }]);
        let local = local_digests(&images);
        assert_eq!(local["registry-1.docker.io/library/nginx:1"], [D1]);
        assert_eq!(local["myreg.local/nginx:1"], [D2]);
    }

    #[test]
    fn only_a_lost_link_or_session_ends_the_check() {
        use super::super::rpc::RpcError;
        for fatal in [
            Error::Closed,
            Error::LoggedOut,
            Error::Connect {
                what: "x".to_owned(),
                source: None,
            },
        ] {
            assert!(config_error(fatal).is_err());
        }
        let rpc = Error::Rpc(Box::new(RpcError {
            code: -32001,
            message: None,
            data: None,
        }));
        for per_app in [rpc, Error::TooManyCalls, Error::Protocol("x".to_owned())] {
            assert_eq!(
                config_error(per_app).ok().as_deref(),
                Some("couldn't read its compose file")
            );
        }
        assert_eq!(
            config_error(Error::Timeout).ok().as_deref(),
            Some("the NAS took too long to send its compose file")
        );
    }

    #[test]
    fn every_image_gets_a_status_and_each_tag_is_asked_once() {
        let local = local_digests(&json!([
            {"repo_tags": ["nginx:1"], "repo_digests": [format!("docker.io/library/nginx@{D1}")]},
            {"repo_tags": ["ghcr.io/a/b:latest"], "repo_digests": [format!("ghcr.io/a/b@{D1}")]},
            {"repo_tags": ["built:local"], "repo_digests": []},
            {"repo_tags": ["quay.io/x/y:1"], "repo_digests": [format!("quay.io/x/y@{D1}")]},
        ]));
        let configs = vec![
            (
                "web".to_owned(),
                Ok(json!({"services": {
                    "app": {"image": "docker.io/library/nginx:1"},
                    "cache": {"image": "ghcr.io/a/b"},
                    "db": {"image": "${DB_IMAGE}"},
                    "pinned": {"image": format!("redis@{D2}")},
                    "gone": {"image": "never/pulled:2"},
                    "local": {"image": "built:local"},
                    "bad": {"image": "Not An Image"},
                    "slow": {"image": "quay.io/x/y:1"},
                }})),
            ),
            (
                "other".to_owned(),
                Ok(json!({"services": {"proxy": {"image": "nginx:1"}}})),
            ),
            (
                "broken".to_owned(),
                Err("couldn't read its compose file".to_owned()),
            ),
        ];
        let plan = Plan::new(configs, &local);
        let asked: Vec<&str> = plan.remote.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            asked,
            [
                "registry-1.docker.io/library/nginx:1",
                "ghcr.io/a/b:latest",
                "quay.io/x/y:1"
            ]
        );
        let remote = HashMap::from([
            (asked[0].to_owned(), Ok(D2.to_owned())),
            (asked[1].to_owned(), Ok(D1.to_owned())),
        ]);
        let result = plan.finish(&local, &remote);
        let web = &result.apps[0];
        assert_eq!(web.app, "web");
        assert!(web.update);
        let status: HashMap<&str, (ImageStatus, Option<&str>)> = web
            .images
            .iter()
            .map(|i| (i.service.as_str(), (i.status, i.reason.as_deref())))
            .collect();
        use ImageStatus::*;
        assert_eq!(status["app"], (Update, None));
        assert_eq!(status["cache"], (Current, None));
        assert_eq!(
            status["db"],
            (Skipped, Some("the image name uses a variable"))
        );
        assert_eq!(status["pinned"], (Pinned, None));
        assert_eq!(status["gone"], (NotPulled, None));
        assert_eq!(status["local"].0, Skipped);
        assert_eq!(
            status["bad"],
            (Skipped, Some("not an image name truelite can read"))
        );
        assert_eq!(status["slow"], (Failed, Some("the check took too long")));
        assert_eq!(result.apps[1].images[0].status, Update);
        let broken = &result.apps[2];
        assert!(!broken.update && broken.images.is_empty());
        assert_eq!(
            broken.error.as_deref(),
            Some("couldn't read its compose file")
        );
        let wire = serde_json::to_value(&result.apps[1]).unwrap();
        assert_eq!(
            wire,
            json!({"app": "other", "update": true, "images": [
                {"service": "proxy", "image": "nginx:1", "status": "update"}]})
        );
    }
}
