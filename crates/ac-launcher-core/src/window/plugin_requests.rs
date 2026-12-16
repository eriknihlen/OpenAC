//! What an install, an update or a removal of a plugin is asked with, and
//! the install itself: the same for the window's dialogs and for a program
//! that manages the launcher through its API. Nothing here changes the
//! window's state, so the slow steps run on any thread.

use std::path::{Path, PathBuf};

use super::install_dialog::{InstallDialogRequest, LocalZipSource, PluginCharacterOption};
use super::plugins::PluginComposition;
use super::plugins_panel::{AddFromUrlChoice, PluginInstalledRow};
use crate::cancel::CancelToken;
use crate::orchestration::LauncherStateSnapshot;
use crate::plugins::{
    CLIENT_NEEDED_REFUSAL, InstalledPluginSource, LocalPluginZipPreview, PermissionDeclaration,
    PluginInstallResult, PluginManifest, PluginReleaseCandidates, PluginReleaseChannel,
    PluginReleaseResolution, PluginReleaseResolveResult, PluginReleaseResolver,
    PluginRepositoryResolution, github, is_built_for_csharp,
};
use crate::updates::{ClientVersionResolution, LauncherVersion};

pub(super) const RATE_LIMITED: &str = "GitHub is rate limiting; try later.";
const NOT_CHECKED: &str = "This plugin's details could not be checked.";

/// Reads a plugin's `plugin.json` from its folder.
pub(super) fn read_manifest(directory: &Path) -> Option<PluginManifest> {
    std::fs::read_to_string(directory.join("plugin.json"))
        .ok()
        .and_then(|text| PluginManifest::parse(&text).ok())
}

/// Why the list in effect blocks this release, if it does.
pub(super) fn block_reason(
    backend: &PluginComposition,
    manifest: &PluginManifest,
) -> Option<String> {
    let version = LauncherVersion::try_parse(&manifest.version);
    backend.current_catalog().and_then(|catalog| {
        catalog
            .block_reason(&manifest.id, version.as_ref())
            .map(str::to_owned)
    })
}

/// Whether plugin `id` of `repo` is on the list: the list names plugins,
/// and a repository can publish several, listed or not.
pub(super) fn is_listed(backend: Option<&PluginComposition>, repo: &str, id: &str) -> bool {
    backend
        .and_then(PluginComposition::current_catalog)
        .is_some_and(|catalog| {
            catalog.entries_for_this_client().any(|entry| {
                entry.repo.eq_ignore_ascii_case(repo) && entry.id.eq_ignore_ascii_case(id)
            })
        })
}

/// Who a first install is turned on for: one choice per account, named
/// "account (server)".
pub(super) fn character_options(
    snapshot: Option<&LauncherStateSnapshot>,
) -> Vec<PluginCharacterOption> {
    snapshot
        .into_iter()
        .flat_map(|snapshot| snapshot.servers.iter())
        .flat_map(|server| server.accounts.iter())
        .map(|account| PluginCharacterOption {
            server_name: account.server_name.clone(),
            account_name: account.account_name.clone(),
            character_name: String::new(),
            display_name: format!("{} ({})", account.account_name, account.server_name),
        })
        .collect()
}

/// Who to name in an update's keep-enabled choice: every account whose list
/// has this id, and every character whose own list has it.
pub(super) fn characters_with_plugin_enabled(
    snapshot: Option<&LauncherStateSnapshot>,
    plugin_id: &str,
) -> Vec<String> {
    let has = |plugins: &[String]| plugins.iter().any(|id| id.eq_ignore_ascii_case(plugin_id));
    let mut names = Vec::new();
    for account in snapshot
        .into_iter()
        .flat_map(|snapshot| snapshot.servers.iter())
        .flat_map(|server| server.accounts.iter())
    {
        if has(&account.plugins) {
            names.push(format!(
                "{} ({})",
                account.account_name, account.server_name
            ));
        }
        names.extend(
            account
                .characters
                .iter()
                .filter(|character| character.has_own_plugins && has(&character.plugins))
                .map(|character| {
                    format!(
                        "{} ({}@{})",
                        character.name, account.account_name, account.server_name
                    )
                }),
        );
    }
    names
}

/// An installed plugin's update; none when the row offers none.
pub(super) fn update_request(
    backend: Option<&PluginComposition>,
    snapshot: Option<&LauncherStateSnapshot>,
    row: &PluginInstalledRow,
) -> Option<InstallDialogRequest> {
    let (update, repo) = (row.update.clone()?, row.info.repo.clone()?);
    Some(InstallDialogRequest {
        is_listed: is_listed(backend, &repo, &row.info.id),
        repo,
        plugin_id: row.info.id.clone(),
        display_name: row.info.display_name.clone(),
        is_update: true,
        offered_version: Some(update.version),
        pinned_tag: Some(update.tag),
        channel: None,
        characters: character_options(snapshot),
        permissions: Some(update.permissions),
        installed_permissions: Some(row.permissions.clone()),
        affected_characters: characters_with_plugin_enabled(snapshot, &row.info.id),
        local_zip: None,
    })
}

/// A plugin a repository publishes, unless it is blocked.
pub(super) fn repository_request(
    backend: &PluginComposition,
    snapshot: Option<&LauncherStateSnapshot>,
    repo: String,
    resolution: PluginReleaseResolution,
) -> Result<InstallDialogRequest, String> {
    let manifest = resolution.manifest;
    if let Some(reason) = block_reason(backend, &manifest) {
        return Err(format!("'{}' is blocked: {reason}", manifest.id));
    }
    Ok(InstallDialogRequest {
        is_listed: is_listed(Some(backend), &repo, &manifest.id),
        repo,
        plugin_id: manifest.id.clone(),
        display_name: manifest.display_name.clone(),
        is_update: false,
        offered_version: Some(manifest.version.clone()),
        pinned_tag: Some(resolution.tag),
        channel: None,
        characters: character_options(snapshot),
        permissions: Some(manifest.permissions),
        installed_permissions: None,
        affected_characters: Vec::new(),
        local_zip: None,
    })
}

/// A plugin release ZIP on this computer, once it was inspected.
pub(super) fn local_zip_request(
    backend: Option<&PluginComposition>,
    client: Option<&ClientVersionResolution>,
    snapshot: Option<&LauncherStateSnapshot>,
    path: &Path,
    preview: LocalPluginZipPreview,
) -> Result<InstallDialogRequest, String> {
    let manifest = preview.manifest;
    let installed = backend.and_then(|backend| {
        let catalog = backend.current_catalog();
        backend.find_installed(&manifest.id, client, catalog.as_ref())
    });
    if let Some(installed) = &installed {
        if installed.source != InstalledPluginSource::Direct
            || installed.refusal.is_some()
            || installed.has_duplicate
        {
            return Err(format!(
                "'{}' already has a conflicting installation.",
                manifest.id
            ));
        }
        if let (Some(current), Some(offered)) = (
            LauncherVersion::try_parse(&installed.version),
            LauncherVersion::try_parse(&manifest.version),
        ) && offered <= current
        {
            return Err(format!(
                "'{}' {} is not newer than the installed {}.",
                manifest.id, manifest.version, installed.version
            ));
        }
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(InstallDialogRequest {
        repo: format!("Local ZIP: {file_name}"),
        plugin_id: manifest.id.clone(),
        display_name: manifest.display_name.clone(),
        is_listed: false,
        is_update: installed.is_some(),
        offered_version: Some(manifest.version.clone()),
        pinned_tag: None,
        channel: None,
        characters: character_options(snapshot),
        permissions: Some(manifest.permissions.clone()),
        installed_permissions: installed.as_ref().map(|info| {
            read_manifest(&info.directory).map_or_else(Vec::new, |found| found.permissions)
        }),
        affected_characters: if installed.is_some() {
            characters_with_plugin_enabled(snapshot, &manifest.id)
        } else {
            Vec::new()
        },
        local_zip: Some(LocalZipSource {
            path: path.to_path_buf(),
            sha256: preview.sha256,
        }),
    })
}

/// What a repository's plugins come to for Add from URL.
pub(super) enum RepositoryPlugins {
    /// It publishes none this client can use.
    Nothing(String),
    /// Everything it publishes is installed already.
    AllInstalled(String),
    /// The one it publishes is installed from somewhere else.
    InstalledElsewhere(String),
    /// One to offer (the first blocked one when nothing else is left, so
    /// that the block can be said).
    One(Box<PluginReleaseResolution>),
    /// Several to pick from, by name; blocked ones are left out.
    Several(Vec<AddFromUrlChoice>),
}

/// Sorts what `repo` was found to publish.
pub(super) fn sort_repository(
    backend: &PluginComposition,
    repo: &str,
    found: PluginRepositoryResolution,
) -> RepositoryPlugins {
    backend.log_index_warning_text(repo, found.index_warning.as_deref());
    backend.log_plugins_not_searched(repo, found.not_searched);
    if found.plugins.is_empty() {
        return RepositoryPlugins::Nothing(repository_failure(found.failure));
    }
    let (installed, fresh): (Vec<_>, Vec<_>) = found
        .plugins
        .into_iter()
        .partition(|plugin| backend.find_record(&plugin.manifest.id).is_some());
    // A blocked plugin is never one of the choices; it is said only when
    // nothing else could be added.
    let (mut blocked, mut fresh): (Vec<_>, Vec<_>) = fresh
        .into_iter()
        .partition(|plugin| block_reason(backend, &plugin.manifest).is_some());
    match fresh.len() {
        0 if !blocked.is_empty() => RepositoryPlugins::One(Box::new(blocked.remove(0))),
        0 => {
            let [only] = installed.as_slice() else {
                return RepositoryPlugins::AllInstalled(
                    "Every plugin of that repository is already installed.".into(),
                );
            };
            let manifest = &only.manifest;
            match backend.find_record(&manifest.id) {
                Some(record) if !record.repo.eq_ignore_ascii_case(repo) => {
                    RepositoryPlugins::InstalledElsewhere(format!(
                        "'{}' is already installed from '{}'.",
                        manifest.id, record.repo
                    ))
                }
                _ => RepositoryPlugins::AllInstalled(format!(
                    "{} is already installed.",
                    manifest.display_name
                )),
            }
        }
        1 => RepositoryPlugins::One(Box::new(fresh.remove(0))),
        _ => {
            let mut choices: Vec<AddFromUrlChoice> = fresh
                .into_iter()
                .map(|resolution| AddFromUrlChoice {
                    repo: repo.to_owned(),
                    display_name: resolution.manifest.display_name.clone(),
                    version: resolution.manifest.version.clone(),
                    resolution: Box::new(resolution),
                })
                .collect();
            choices.sort_by_key(|choice| choice.display_name.to_lowercase());
            RepositoryPlugins::Several(choices)
        }
    }
}

/// Why nothing of a repository can be added.
fn repository_failure(failure: PluginReleaseResolveResult) -> String {
    match failure {
        PluginReleaseResolveResult::RateLimited => RATE_LIMITED.into(),
        PluginReleaseResolveResult::Invalid(reason) => {
            if is_built_for_csharp(&crate::plugins::ManifestError(reason)) {
                "That repository's release is built for OpenAC (C#), not this client.".into()
            } else {
                "That repository's plugin.json could not be read.".into()
            }
        }
        PluginReleaseResolveResult::Prerelease(message) => message,
        PluginReleaseResolveResult::Success(_) | PluginReleaseResolveResult::Unavailable => {
            "No release for this client was found for that repository (its releases must be tagged \
             wasm-v<version>, or wasm-<plugin id>-v<version>)."
                .into()
        }
    }
}

pub(super) struct FoundManifest {
    pub(super) manifest: PluginManifest,
    pub(super) tag: String,
    pub(super) candidates: PluginReleaseCandidates,
}

pub(super) enum ManifestFetch {
    Found(Box<FoundManifest>),
    RateLimited,
    Message(String),
    Failed,
}

/// Resolves plugin `id` of `repo` on `channel`, as the update check and
/// Discover do.
pub(super) fn fetch_plugin_manifest(
    backend: &PluginComposition,
    resolver: &PluginReleaseResolver,
    repo: &str,
    id: &str,
    channel: PluginReleaseChannel,
) -> ManifestFetch {
    let Ok(candidates) = resolver.resolve_plugin_candidates(repo, id, channel, &CancelToken::new())
    else {
        return ManifestFetch::Failed;
    };
    backend.log_index_warning(repo, &candidates);
    match candidates.for_channel(channel).clone() {
        PluginReleaseResolveResult::Success(resolution) => {
            ManifestFetch::Found(Box::new(FoundManifest {
                manifest: resolution.manifest,
                tag: resolution.tag,
                candidates,
            }))
        }
        PluginReleaseResolveResult::RateLimited => ManifestFetch::RateLimited,
        PluginReleaseResolveResult::Prerelease(message) => ManifestFetch::Message(message),
        PluginReleaseResolveResult::Invalid(_) | PluginReleaseResolveResult::Unavailable => {
            ManifestFetch::Message(NOT_CHECKED.into())
        }
    }
}

/// Resolves the latest tag right before an install that had none pinned.
fn resolve_latest_tag(
    backend: &PluginComposition,
    repo: &str,
    id: &str,
    channel: PluginReleaseChannel,
    cancel: &CancelToken,
) -> Result<String, String> {
    match backend
        .release_resolver
        .resolve_plugin(repo, id, channel, cancel)
        .map_err(|error| error.to_string())?
    {
        PluginReleaseResolveResult::Success(resolution) => Ok(resolution.tag),
        PluginReleaseResolveResult::RateLimited => Err(RATE_LIMITED.into()),
        PluginReleaseResolveResult::Prerelease(message) => Err(message),
        PluginReleaseResolveResult::Invalid(_) => {
            Err("That repository's plugin.json could not be read.".into())
        }
        PluginReleaseResolveResult::Unavailable => Err("The plugin release is unavailable.".into()),
    }
}

/// Installs what `request` names. `displayed` is what was consented to: the
/// installer refuses a release that declares anything else.
pub(super) fn run_install(
    backend: &PluginComposition,
    request: &InstallDialogRequest,
    displayed: &[PermissionDeclaration],
    client: Option<&ClientVersionResolution>,
    cancel: &CancelToken,
) -> Result<PluginInstallResult, String> {
    let told = |error: crate::updates::UpdateError| {
        if error.is_cancelled() {
            return "Install cancelled.".to_owned();
        }
        let text = error.to_string();
        if text.trim().is_empty() {
            "The install failed.".to_owned()
        } else {
            text
        }
    };
    if let Some(local) = &request.local_zip {
        let catalog = backend.current_catalog();
        return backend
            .installer
            .install_local_zip(
                &local.path,
                &local.sha256,
                catalog.as_ref(),
                client,
                displayed,
                cancel,
            )
            .map_err(told);
    }
    let tag = match request.pinned_tag.clone() {
        Some(tag) => tag,
        None => resolve_latest_tag(
            backend,
            &request.repo,
            &request.plugin_id,
            request.channel.unwrap_or(PluginReleaseChannel::Stable),
            cancel,
        )?,
    };
    let catalog = backend.current_catalog();
    backend
        .installer
        .install_or_update(
            &request.repo,
            &tag,
            catalog.as_ref(),
            client,
            Some(displayed),
            request.channel,
            cancel,
        )
        .map_err(told)
}

/// Where a new plugin comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallSource {
    /// The plugin list, by plugin id.
    Listed {
        /// The plugin id.
        id: String,
        /// The channel to take it from.
        channel: PluginReleaseChannel,
    },
    /// A repository, `https://github.com/owner/name`.
    Repository {
        /// The address.
        url: String,
        /// Which plugin, when the repository publishes several.
        id: Option<String>,
        /// The channel to look on.
        channel: PluginReleaseChannel,
    },
    /// A plugin release ZIP on this computer.
    Zip(PathBuf),
}

/// What looking a plugin up found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoundInstall {
    /// One plugin, with what it would be allowed to do.
    One(Box<InstallDialogRequest>),
    /// The repository publishes several (id, name, version): one must be
    /// named.
    Several(Vec<(String, String, String)>),
}

/// Looks up what `source` names, as the window does before it shows its
/// install dialog. Uses the network: call it from a worker.
///
/// # Errors
/// Why there is nothing to install.
pub fn find_install(
    backend: &PluginComposition,
    client: Option<&ClientVersionResolution>,
    snapshot: &LauncherStateSnapshot,
    source: &InstallSource,
) -> Result<FoundInstall, String> {
    let one = |request| Ok(FoundInstall::One(Box::new(request)));
    if client.and_then(|client| client.version.as_ref()).is_none() {
        return Err(CLIENT_NEEDED_REFUSAL.to_owned());
    }
    match source {
        InstallSource::Listed { id, channel } => {
            let catalog = backend.current_catalog().ok_or(
                "The plugin list has not been read yet; refresh it and try again.".to_owned(),
            )?;
            let entry = catalog
                .entries_for_this_client()
                .find(|entry| entry.id.eq_ignore_ascii_case(id))
                .ok_or_else(|| format!("'{id}' is not on the plugin list."))?;
            if backend
                .find_installed(&entry.id, client, Some(&catalog))
                .is_some()
            {
                return Err(format!("'{}' is already installed.", entry.id));
            }
            let found = match fetch_plugin_manifest(
                backend,
                &backend.release_resolver,
                &entry.repo,
                &entry.id,
                *channel,
            ) {
                ManifestFetch::Found(found) => *found,
                ManifestFetch::RateLimited => return Err(RATE_LIMITED.into()),
                ManifestFetch::Message(message) => return Err(message),
                ManifestFetch::Failed => return Err(NOT_CHECKED.into()),
            };
            let resolution = PluginReleaseResolution {
                tag: found.tag,
                manifest_bytes: Vec::new(),
                manifest: found.manifest,
            };
            let request =
                repository_request(backend, Some(snapshot), entry.repo.clone(), resolution)?;
            one(InstallDialogRequest {
                plugin_id: entry.id.clone(),
                display_name: entry.name.clone(),
                channel: Some(*channel),
                ..request
            })
        }
        InstallSource::Repository { url, id, channel } => {
            let repo = github::try_parse_repo_url(url)
                .ok_or("Enter a URL like https://github.com/owner/name.")?;
            let found = backend
                .release_resolver
                .resolve_repository(&repo, *channel, &CancelToken::new())
                .map_err(|error| error.to_string())?;
            let offer = |resolution: PluginReleaseResolution| {
                one(repository_request(
                    backend,
                    Some(snapshot),
                    repo.clone(),
                    resolution,
                )?)
            };
            let wanted = |resolution: &PluginReleaseResolution| {
                id.as_deref()
                    .is_none_or(|id| resolution.manifest.id.eq_ignore_ascii_case(id))
            };
            let not_there = || {
                Err(format!(
                    "That repository publishes no plugin '{}' to add.",
                    id.as_deref().unwrap_or_default()
                ))
            };
            match sort_repository(backend, &repo, found) {
                RepositoryPlugins::Nothing(why)
                | RepositoryPlugins::AllInstalled(why)
                | RepositoryPlugins::InstalledElsewhere(why) => Err(why),
                RepositoryPlugins::One(resolution) if wanted(&resolution) => offer(*resolution),
                RepositoryPlugins::One(_) => not_there(),
                RepositoryPlugins::Several(choices) if id.is_none() => Ok(FoundInstall::Several(
                    choices
                        .into_iter()
                        .map(|choice| {
                            (
                                choice.resolution.manifest.id.clone(),
                                choice.display_name,
                                choice.version,
                            )
                        })
                        .collect(),
                )),
                RepositoryPlugins::Several(choices) => choices
                    .into_iter()
                    .map(|choice| *choice.resolution)
                    .find(wanted)
                    .map_or_else(not_there, offer),
            }
        }
        InstallSource::Zip(path) => {
            let preview = backend
                .installer
                .inspect_local_zip(path, &CancelToken::new())
                .map_err(|error| {
                    let text = error.to_string();
                    if text.trim().is_empty() {
                        "Could not read that plugin ZIP.".to_owned()
                    } else {
                        text
                    }
                })?;
            one(local_zip_request(
                Some(backend),
                client,
                Some(snapshot),
                path,
                preview,
            )?)
        }
    }
}
