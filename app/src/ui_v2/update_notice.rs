//! App updates: the first-run question about update checks, the "new version"
//! notice and the Settings card. The desktop backend owns the preferences and
//! the network check (`desktop/src/update_check.rs`); the standalone web build
//! has nothing to update and renders none of this.

use std::future::Future;

use arcadestr_core::update_check::{InstallKind, UpdateInstallProgress, UpdateStatus};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::ui_v2::components::{
    Dialog, DialogClosePolicy, DialogCloseRequest, DialogDismissal, DialogWidth,
};

/// Shared update state, provided once by the root `App`.
#[derive(Clone, Copy)]
pub struct UpdateContext {
    status: RwSignal<Option<UpdateStatus>>,
    /// Version whose notice was closed with "Later" during this session.
    later: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
    installing: RwSignal<bool>,
    progress: RwSignal<Option<UpdateInstallProgress>>,
    error: RwSignal<Option<String>>,
    check_message: RwSignal<Option<String>>,
}

#[cfg(not(feature = "web"))]
mod bridge {
    use arcadestr_core::update_check::UpdateStatus;
    use serde_json::json;

    pub async fn status() -> Result<UpdateStatus, String> {
        crate::tauri_invoke::invoke("get_update_status", json!({})).await
    }

    pub async fn set_enabled(enabled: bool) -> Result<UpdateStatus, String> {
        crate::tauri_invoke::invoke("set_update_checks_enabled", json!({ "enabled": enabled }))
            .await
    }

    pub async fn check_now() -> Result<UpdateStatus, String> {
        crate::tauri_invoke::invoke("check_for_updates_now", json!({})).await
    }

    pub async fn skip(version: String) -> Result<UpdateStatus, String> {
        crate::tauri_invoke::invoke("skip_update_version", json!({ "version": version })).await
    }

    pub async fn open_release_page() -> Result<(), String> {
        crate::tauri_invoke::invoke_void("open_update_release_page", json!({})).await
    }

    pub async fn open_download_page() -> Result<(), String> {
        crate::tauri_invoke::invoke_void("open_update_download_page", json!({})).await
    }

    pub async fn install() -> Result<(), String> {
        crate::tauri_invoke::invoke_void("install_update", json!({})).await
    }
}

#[cfg(feature = "web")]
mod bridge {
    use arcadestr_core::update_check::UpdateStatus;

    const UNAVAILABLE: &str = "Updates are managed by the desktop app.";

    pub async fn set_enabled(_enabled: bool) -> Result<UpdateStatus, String> {
        Err(UNAVAILABLE.into())
    }
    pub async fn check_now() -> Result<UpdateStatus, String> {
        Err(UNAVAILABLE.into())
    }
    pub async fn skip(_version: String) -> Result<UpdateStatus, String> {
        Err(UNAVAILABLE.into())
    }
    pub async fn open_release_page() -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
    pub async fn open_download_page() -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
    pub async fn install() -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }
}

/// Creates the update state, loads it from the backend and follows its
/// events. In the web build the status stays `None`, so nothing renders.
pub fn provide_update_context() -> UpdateContext {
    let context = UpdateContext {
        status: RwSignal::new(None),
        later: RwSignal::new(None),
        busy: RwSignal::new(false),
        installing: RwSignal::new(false),
        progress: RwSignal::new(None),
        error: RwSignal::new(None),
        check_message: RwSignal::new(None),
    };
    provide_context(context);

    #[cfg(not(feature = "web"))]
    {
        use arcadestr_core::update_check::{UPDATE_PROGRESS_EVENT, UPDATE_STATUS_EVENT};
        let status = context.status;
        let progress = context.progress;
        spawn_local(async move {
            // Listen before loading so a status change in between is not lost.
            let status_listener =
                crate::tauri_invoke::listen(UPDATE_STATUS_EVENT, move |payload| {
                    if let Ok(update) = serde_json::from_value::<UpdateStatus>(payload) {
                        status.set(Some(update));
                    }
                })
                .await;
            match status_listener {
                Ok(cleanup) => std::mem::forget(cleanup),
                Err(error) => web_sys::console::error_1(
                    &format!("[updates] status listener failed: {error}").into(),
                ),
            }
            let progress_listener =
                crate::tauri_invoke::listen(UPDATE_PROGRESS_EVENT, move |payload| {
                    if let Ok(value) = serde_json::from_value::<UpdateInstallProgress>(payload) {
                        progress.set(Some(value));
                    }
                })
                .await;
            match progress_listener {
                Ok(cleanup) => std::mem::forget(cleanup),
                Err(error) => web_sys::console::error_1(
                    &format!("[updates] progress listener failed: {error}").into(),
                ),
            }
            match bridge::status().await {
                Ok(update) => status.set(Some(update)),
                Err(error) => web_sys::console::error_1(
                    &format!("[updates] could not read update status: {error}").into(),
                ),
            }
        });
    }

    context
}

impl UpdateContext {
    fn set_enabled(self, enabled: bool) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            match bridge::set_enabled(enabled).await {
                Ok(status) => self.status.set(Some(status)),
                Err(error) => self.error.set(Some(error)),
            }
            self.busy.set(false);
        });
    }

    fn check_now(self) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        self.check_message.set(None);
        spawn_local(async move {
            match bridge::check_now().await {
                Ok(status) => {
                    self.check_message.set(Some(check_result_message(&status)));
                    // An explicit check shows the notice again even after "Later".
                    self.later.set(None);
                    self.status.set(Some(status));
                }
                Err(error) => self.error.set(Some(error)),
            }
            self.busy.set(false);
        });
    }

    fn skip(self, version: String) {
        self.error.set(None);
        spawn_local(async move {
            match bridge::skip(version).await {
                Ok(status) => self.status.set(Some(status)),
                Err(error) => self.error.set(Some(error)),
            }
        });
    }

    fn open_page(self, open: impl Future<Output = Result<(), String>> + 'static) {
        self.error.set(None);
        spawn_local(async move {
            if let Err(error) = open.await {
                self.error.set(Some(error));
            }
        });
    }

    fn install(self) {
        if self.installing.get_untracked() {
            return;
        }
        self.installing.set(true);
        self.progress.set(None);
        self.error.set(None);
        spawn_local(async move {
            // On success the app restarts and this never returns.
            if let Err(error) = bridge::install().await {
                self.error.set(Some(error));
            }
            self.installing.set(false);
        });
    }
}

fn check_result_message(status: &UpdateStatus) -> String {
    match &status.available {
        Some(update) => format!("Version {} is available.", update.version),
        None => format!("You have the latest version ({}).", status.current_version),
    }
}

/// Instructions for builds that cannot update themselves.
fn manual_install_hint(kind: InstallKind) -> &'static str {
    match kind {
        InstallKind::InApp => "",
        InstallKind::Deb => {
            "Download the new .deb package and install it over this one. Your accounts and library are kept."
        }
        InstallKind::Rpm => {
            "Download the new .rpm package and install it over this one. Your accounts and library are kept."
        }
        InstallKind::Manual => {
            "Download the package for your system and install it over this one. Your accounts and library are kept."
        }
    }
}

fn progress_label(progress: Option<UpdateInstallProgress>) -> String {
    match progress {
        Some(UpdateInstallProgress {
            downloaded,
            total: Some(total),
        }) if total > 0 => {
            let percent = downloaded.saturating_mul(100) / total;
            format!("Downloading update… {}%", percent.min(100))
        }
        Some(_) => "Downloading update…".to_string(),
        None => "Preparing update…".to_string(),
    }
}

/// First-run question and the floating "new version" notice. Mounted once at
/// the app root, so it also appears on the sign-in screen.
#[component]
pub fn UpdateNotice() -> impl IntoView {
    let Some(context) = use_context::<UpdateContext>() else {
        return ().into_any();
    };
    let status = context.status;
    let ask_first = Signal::derive(move || {
        status
            .get()
            .is_some_and(|status| !status.notice_acknowledged)
    });
    let notice = Signal::derive(move || {
        let status = status.get()?;
        let update = status.available?;
        (context.later.get().as_deref() != Some(update.version.as_str())).then_some((
            update,
            status.install_kind,
            status.current_version,
        ))
    });

    view! {
        <Dialog
            id="update-checks-notice"
            open=ask_first
            title="Check for updates?"
            kicker="App updates"
            description="Arcadestr can check GitHub for new versions about twice a day and tell you when one is available. GitHub can see your IP address when it does. You can change this any time in Settings → App updates."
            width=DialogWidth::Compact
            policy=DialogClosePolicy::NonDismissible
            dismissal=DialogDismissal::blocked()
            busy=Signal::derive(move || context.busy.get())
            on_close=UnsyncCallback::new(|_: DialogCloseRequest| {})
            actions=move || view! {
                <button
                    type="button"
                    class="v2-btn-ghost"
                    disabled=move || context.busy.get()
                    on:click=move |_| context.set_enabled(false)
                >"Turn off update checks"</button>
                <button
                    type="button"
                    class="v2-btn-primary"
                    disabled=move || context.busy.get()
                    on:click=move |_| context.set_enabled(true)
                >"Keep update checks on"</button>
            }
        >
            {move || context.error.get().filter(|_| ask_first.get()).map(|error| view! {
                <p class="v2-settings-alert v2-settings-alert-error" role="alert">{error}</p>
            })}
        </Dialog>

        {move || notice.get().map(|(update, kind, current)| {
            let skip_version = update.version.clone();
            let later_version = update.version.clone();
            let has_notes = !update.notes.is_empty();
            let in_app = kind == InstallKind::InApp;
            view! {
                <aside class="v2-store-notice v2-update-notice" role="status" aria-label="App update">
                    <p class="v2-store-kicker">"Update available"</p>
                    <strong class="v2-update-notice-title">
                        {format!("Arcadestr {} is available", update.version)}
                    </strong>
                    <span class="v2-update-notice-meta">{format!("You have {current}.")}</span>
                    {(!in_app).then(|| view! { <p class="v2-update-notice-hint">{manual_install_hint(kind)}</p> })}
                    {has_notes.then(|| view! {
                        <details class="v2-update-notice-notes">
                            <summary>"What's new"</summary>
                            <pre>{update.notes.clone()}</pre>
                        </details>
                    })}
                    <Show when=move || context.installing.get()>
                        <p class="v2-update-notice-hint" role="status">{move || progress_label(context.progress.get())}</p>
                    </Show>
                    {move || context.error.get().filter(|_| !ask_first.get()).map(|error| view! {
                        <p class="v2-settings-alert v2-settings-alert-error" role="alert">{error}</p>
                    })}
                    <div class="v2-update-notice-actions">
                        {if in_app {
                            view! {
                                <button type="button" class="v2-btn-primary" disabled=move || context.installing.get() on:click=move |_| context.install()>
                                    {move || if context.installing.get() { "Updating…" } else { "Update and restart" }}
                                </button>
                                <button type="button" class="v2-btn-ghost" disabled=move || context.installing.get() on:click=move |_| context.open_page(bridge::open_release_page())>"Release page"</button>
                            }.into_any()
                        } else {
                            view! {
                                <button type="button" class="v2-btn-primary" on:click=move |_| context.open_page(bridge::open_download_page())>"Download"</button>
                            }.into_any()
                        }}
                        <button type="button" class="v2-btn-ghost" disabled=move || context.installing.get() on:click=move |_| context.skip(skip_version.clone())>"Skip this version"</button>
                        <button type="button" class="v2-btn-ghost" disabled=move || context.installing.get() on:click=move |_| {
                            context.error.set(None);
                            context.later.set(Some(later_version.clone()));
                        }>"Later"</button>
                    </div>
                </aside>
            }
        })}
    }
    .into_any()
}

/// Settings → App updates: the automatic-check toggle and "Check now".
#[component]
pub fn UpdateSettingsCard() -> impl IntoView {
    let Some(context) = use_context::<UpdateContext>() else {
        return ().into_any();
    };
    let status = context.status;
    view! {
        <Show when=move || status.get().is_some()>
            <section class="v2-settings-card" aria-labelledby="settings-updates-title">
                <header class="v2-settings-card-header">
                    <span class="v2-settings-icon material-symbols-outlined" aria-hidden="true">"system_update"</span>
                    <div><p class="v2-store-kicker">"Application"</p><h2 id="settings-updates-title">"App updates"</h2></div>
                </header>
                <p>{move || format!(
                    "You have Arcadestr {}.",
                    status.get().map(|status| status.current_version).unwrap_or_default()
                )}</p>
                <label class="v2-settings-toggle-row">
                    <span>
                        <strong>"Check for new versions automatically"</strong>
                        <small>"Arcadestr asks GitHub about twice a day. GitHub can see your IP address when it does."</small>
                    </span>
                    <input
                        type="checkbox"
                        disabled=move || context.busy.get()
                        prop:checked=move || status.get().is_some_and(|status| status.checks_enabled && status.notice_acknowledged)
                        on:change=move |event| context.set_enabled(event_target_checked(&event))
                    />
                </label>
                <div class="v2-settings-actions">
                    <button type="button" class="v2-btn-secondary" disabled=move || context.busy.get() on:click=move |_| context.check_now()>
                        {move || if context.busy.get() { "Checking…" } else { "Check now" }}
                    </button>
                    <Show when=move || status.get().is_some_and(|status| status.available.is_some())>
                        <button type="button" class="v2-btn-ghost" on:click=move |_| context.open_page(bridge::open_release_page())>"Release page"</button>
                    </Show>
                </div>
                {move || context.check_message.get().map(|message| view! { <p class="v2-settings-alert" role="status">{message}</p> })}
                {move || context.error.get().map(|error| view! { <p class="v2-settings-alert v2-settings-alert-error" role="alert">{error}</p> })}
            </section>
        </Show>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcadestr_core::update_check::AvailableUpdate;

    fn status(available: Option<&str>) -> UpdateStatus {
        UpdateStatus {
            current_version: "0.5.6".into(),
            checks_enabled: true,
            notice_acknowledged: true,
            install_kind: InstallKind::Deb,
            available: available.map(|version| AvailableUpdate {
                version: version.into(),
                notes: String::new(),
                release_url: String::new(),
            }),
        }
    }

    #[test]
    fn check_result_names_the_new_or_current_version() {
        assert_eq!(
            check_result_message(&status(Some("0.6.0"))),
            "Version 0.6.0 is available."
        );
        assert_eq!(
            check_result_message(&status(None)),
            "You have the latest version (0.5.6)."
        );
    }

    #[test]
    fn progress_is_a_bounded_percentage() {
        assert_eq!(progress_label(None), "Preparing update…");
        assert_eq!(
            progress_label(Some(UpdateInstallProgress {
                downloaded: 50,
                total: Some(200)
            })),
            "Downloading update… 25%"
        );
        assert_eq!(
            progress_label(Some(UpdateInstallProgress {
                downloaded: 300,
                total: Some(200)
            })),
            "Downloading update… 100%"
        );
        assert_eq!(
            progress_label(Some(UpdateInstallProgress {
                downloaded: 5,
                total: None
            })),
            "Downloading update…"
        );
        assert_eq!(
            progress_label(Some(UpdateInstallProgress {
                downloaded: 5,
                total: Some(0)
            })),
            "Downloading update…"
        );
    }

    #[test]
    fn only_packages_that_cannot_self_update_get_instructions() {
        assert!(manual_install_hint(InstallKind::InApp).is_empty());
        assert!(manual_install_hint(InstallKind::Deb).contains(".deb"));
        assert!(manual_install_hint(InstallKind::Rpm).contains(".rpm"));
        assert!(!manual_install_hint(InstallKind::Manual).is_empty());
    }
}
