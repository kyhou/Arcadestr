//! Google Drive key backup UI: the login flow (create or restore an account)
//! and the Settings card (back up the active local account).
//!
//! Restore labels come from inside the encrypted backups. Avatars are not
//! loaded on the chooser, so listing accounts makes no network request that
//! could link them together.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::google_backup::{self, passphrase_problem, FoundBackup, GoogleScanResult};
use crate::models::npub_fallback_label;
use crate::ui_v2::views::settings::nip49_modal::Nip49Modal;
use crate::AuthContext;

#[derive(Debug, Clone, PartialEq)]
enum GoogleStep {
    Start,
    Authorizing,
    Unlock {
        backup_count: usize,
    },
    Choose {
        scan: GoogleScanResult,
        backup_count: usize,
    },
    Create,
    Ready {
        result: serde_json::Value,
        npub: String,
    },
}

fn backup_label(backup: &FoundBackup) -> String {
    backup
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| npub_fallback_label(&backup.npub))
}

fn backup_date(timestamp: i64) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    if (0..=253_402_300_799).contains(&timestamp) {
        let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(timestamp as f64 * 1000.0));
        let iso = date.to_iso_string().as_string()?;
        return iso.get(..10).map(str::to_string);
    }
    let _ = timestamp;
    None
}

fn locked_files_note(locked: usize) -> Option<String> {
    match locked {
        0 => None,
        1 => Some("1 other backup did not open with this passphrase.".to_string()),
        n => Some(format!(
            "{n} other backups did not open with this passphrase."
        )),
    }
}

fn unlock_failure_message(scan: &GoogleScanResult) -> String {
    format!(
        "No backup opened with this passphrase. {} Check the passphrase, or create a new account.",
        locked_files_note(scan.locked_files).unwrap_or_default()
    )
}

/// Login-screen flow: connect Google, then restore or create an account.
#[component]
pub fn GoogleLoginPanel(on_exit: Callback<()>) -> impl IntoView {
    let auth = use_context::<AuthContext>().expect("AuthContext not provided");
    let auth_stored = StoredValue::new(auth);

    let step = RwSignal::new(GoogleStep::Start);
    let busy = RwSignal::new(false);
    let status = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let passphrase = RwSignal::new(String::new());
    let confirmation = RwSignal::new(String::new());
    let account_name = RwSignal::new(String::new());
    let show_export = RwSignal::new(false);
    let export_done = RwSignal::new(false);
    // Each async step checks this so a superseded response is discarded.
    let generation = RwSignal::new(0_u64);

    let next_generation = move || {
        generation.update(|value| *value = value.wrapping_add(1));
        generation.get_untracked()
    };
    let is_current = move |value: u64| generation.try_get_untracked() == Some(value);

    let clear_secrets = move || {
        passphrase.set(String::new());
        confirmation.set(String::new());
    };

    on_cleanup(move || {
        spawn_local(async {
            let _ = google_backup::disconnect().await;
        });
    });

    let exit = move || {
        next_generation();
        clear_secrets();
        on_exit.run(());
    };

    let on_connect = move |_| {
        let current = next_generation();
        error.set(None);
        busy.set(true);
        status.set(Some(
            "Finish signing in to Google in your browser, then return here.".to_string(),
        ));
        step.set(GoogleStep::Authorizing);
        spawn_local(async move {
            let result = google_backup::connect().await;
            if !is_current(current) {
                return;
            }
            busy.set(false);
            status.set(None);
            match result {
                Ok(connected) if connected.backup_count == 0 => step.set(GoogleStep::Create),
                Ok(connected) => step.set(GoogleStep::Unlock {
                    backup_count: connected.backup_count,
                }),
                Err(message) => {
                    error.set(Some(message));
                    step.set(GoogleStep::Start);
                }
            }
        });
    };

    let on_cancel_authorization = move |_| {
        next_generation();
        status.set(None);
        step.set(GoogleStep::Start);
        spawn_local(async move {
            let _ = google_backup::cancel().await;
            let _ = busy.try_set(false);
        });
    };

    let on_unlock = move |_| {
        let GoogleStep::Unlock { backup_count } = step.get_untracked() else {
            return;
        };
        let value = passphrase.get_untracked();
        if let Some(problem) = passphrase_problem(&value, None) {
            error.set(Some(problem));
            return;
        }
        let current = next_generation();
        error.set(None);
        busy.set(true);
        status.set(Some("Opening your encrypted backups...".to_string()));
        spawn_local(async move {
            let result = google_backup::scan(value).await;
            if !is_current(current) {
                return;
            }
            busy.set(false);
            status.set(None);
            match result {
                Ok(scan) if scan.accounts.is_empty() => {
                    error.set(Some(unlock_failure_message(&scan)));
                }
                Ok(scan) => step.set(GoogleStep::Choose { scan, backup_count }),
                Err(message) => error.set(Some(message)),
            }
        });
    };

    let restore = move |file_id: String, npub: String| {
        let value = passphrase.get_untracked();
        let current = next_generation();
        error.set(None);
        busy.set(true);
        status.set(Some("Restoring your account...".to_string()));
        spawn_local(async move {
            let result = google_backup::restore_account(file_id, npub, value).await;
            if !is_current(current) {
                return;
            }
            status.set(None);
            match result {
                Ok(result) => {
                    clear_secrets();
                    let _ = google_backup::disconnect().await;
                    if !is_current(current) {
                        return;
                    }
                    let auth = auth_stored.get_value();
                    if let Err(message) = auth.run_local_login(async move { Ok(result) }).await {
                        let _ = error.try_set(Some(message));
                    }
                }
                Err(message) => error.set(Some(message)),
            }
            let _ = busy.try_set(false);
        });
    };

    let on_create = move |_| {
        let value = passphrase.get_untracked();
        let confirm = confirmation.get_untracked();
        if let Some(problem) = passphrase_problem(&value, Some(&confirm)) {
            error.set(Some(problem));
            return;
        }
        let name = account_name.get_untracked().trim().to_string();
        let current = next_generation();
        error.set(None);
        busy.set(true);
        status.set(Some(
            "Creating your key and saving its encrypted backup to Google Drive...".to_string(),
        ));
        spawn_local(async move {
            let result =
                google_backup::create_account(value, (!name.is_empty()).then_some(name)).await;
            if !is_current(current) {
                return;
            }
            status.set(None);
            match result {
                Ok(result) => {
                    clear_secrets();
                    let npub = result
                        .get("account")
                        .and_then(|account| account.get("npub"))
                        .and_then(|npub| npub.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let _ = google_backup::disconnect().await;
                    step.set(GoogleStep::Ready { result, npub });
                }
                Err(message) => error.set(Some(message)),
            }
            let _ = busy.try_set(false);
        });
    };

    let on_continue = move |_| {
        let GoogleStep::Ready { result, .. } = step.get_untracked() else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let auth = auth_stored.get_value();
            let outcome = auth.run_local_login(async move { Ok(result) }).await;
            let _ = busy.try_set(false);
            if let Err(message) = outcome {
                let _ = error.try_set(Some(message));
            }
        });
    };

    let passphrase_field = move |autocomplete: &'static str| {
        view! {
            <label for="google-backup-passphrase">"Backup passphrase"</label>
            <input
                id="google-backup-passphrase"
                class="v2-input"
                type="password"
                autocomplete=autocomplete
                bind:value=passphrase
            />
        }
    };

    view! {
        <section class="v2-auth-focus-card" data-testid="google-backup-flow">
            <p class="v2-store-kicker">"Google Drive backup"</p>
            {move || match step.get() {
                GoogleStep::Start => view! {
                    <h1>"Create or restore with Google"</h1>
                    <p>"Arcadestr creates your Nostr key on this device and keeps it here. An encrypted copy is saved in a hidden Arcadestr folder in your Google Drive. Google does not receive your passphrase or sign for you."</p>
                    <p>"Your browser opens so you can choose a Google account. Arcadestr only asks for access to its own app folder, not your files."</p>
                    <button class="v2-btn-primary" on:click=on_connect disabled=move || busy.get()>"Continue with Google"</button>
                }.into_any(),
                GoogleStep::Authorizing => view! {
                    <h1>"Waiting for Google"</h1>
                    <p>"Choose your Google account in the browser window and allow access to the Arcadestr app folder. This page continues automatically."</p>
                    <button class="v2-btn-ghost" on:click=on_cancel_authorization>"Cancel"</button>
                }.into_any(),
                GoogleStep::Unlock { backup_count } => view! {
                    <h1>"Unlock your backups"</h1>
                    <p>{if backup_count == 1 {
                        "Found 1 encrypted backup in this Google account. Enter the passphrase you chose when you created it.".to_string()
                    } else {
                        format!("Found {backup_count} encrypted backups in this Google account. Enter the passphrase you chose when you created them.")
                    }}</p>
                    {passphrase_field("current-password")}
                    <button class="v2-btn-primary" on:click=on_unlock disabled=move || busy.get()>"Unlock backups"</button>
                    <button class="v2-btn-ghost" disabled=move || busy.get() on:click=move |_| { error.set(None); clear_secrets(); step.set(GoogleStep::Create); }>"Create a new account instead"</button>
                }.into_any(),
                GoogleStep::Choose { scan, backup_count } => {
                    let note = locked_files_note(scan.locked_files);
                    view! {
                        <h1>"Choose an account to restore"</h1>
                        <p>"These accounts are backed up in this Google account with your passphrase."</p>
                        <div class="v2-auth-account-grid">
                            {scan.accounts.into_iter().map(|backup| {
                                let label = backup_label(&backup);
                                let fallback = label.chars().next().unwrap_or('?').to_uppercase().to_string();
                                let file_id = backup.file_id.clone();
                                let npub = backup.npub.clone();
                                view! {
                                    <article class="v2-auth-account-card">
                                        <div class="v2-auth-account-identity">
                                            <div class="v2-auth-account-avatar v2-auth-account-fallback" aria-hidden="true">{fallback}</div>
                                            <div class="v2-auth-account-copy">
                                                <h2>{label}</h2>
                                                <p>{npub_fallback_label(&backup.npub)}</p>
                                                {backup_date(backup.created_at).map(|date| view! {
                                                    <p>{format!("Backed up {date}")}</p>
                                                })}
                                            </div>
                                        </div>
                                        <div class="v2-auth-account-actions">
                                            <button class="v2-btn-primary" disabled=move || busy.get() on:click=move |_| restore(file_id.clone(), npub.clone())>"Restore"</button>
                                        </div>
                                    </article>
                                }
                            }).collect::<Vec<_>>()}
                        </div>
                        {note.map(|note| view! { <p class="v2-auth-live">{note}</p> })}
                        <button class="v2-btn-ghost" disabled=move || busy.get() on:click=move |_| {
                            clear_secrets();
                            error.set(None);
                            step.set(GoogleStep::Unlock { backup_count });
                        }>"Try another passphrase"</button>
                        <button class="v2-btn-ghost" disabled=move || busy.get() on:click=move |_| {
                            // Keep the unlocked passphrase so the new account
                            // opens alongside the others.
                            confirmation.set(passphrase.get_untracked());
                            error.set(None);
                            step.set(GoogleStep::Create);
                        }>"Create another account"</button>
                    }.into_any()
                }
                GoogleStep::Create => view! {
                    <h1>"Create your account"</h1>
                    <p>"Use a unique passphrase of several random words (at least 12 characters). You need it and this Google account to restore your account on another device. Arcadestr and Google cannot recover a forgotten passphrase."</p>
                    <label for="google-backup-name">"Account label (optional)"</label>
                    <input id="google-backup-name" class="v2-input" type="text" autocomplete="off" bind:value=account_name />
                    {passphrase_field("new-password")}
                    <label for="google-backup-confirm">"Confirm passphrase"</label>
                    <input id="google-backup-confirm" class="v2-input" type="password" autocomplete="new-password" bind:value=confirmation />
                    <button class="v2-btn-primary" on:click=on_create disabled=move || busy.get()>"Create account"</button>
                }.into_any(),
                GoogleStep::Ready { npub, .. } => {
                    let label = npub_fallback_label(&npub);
                    view! {
                        <h1>"Your account is ready"</h1>
                        <p>{format!("Public key {label}. An encrypted backup is saved in your Google Drive.")}</p>
                        <p>"Google Drive should not be your only backup: its app data can be deleted. Save a second encrypted copy that you keep yourself."</p>
                        <button class="v2-btn-secondary" disabled=move || busy.get() on:click=move |_| show_export.set(true)>"Save encrypted key backup"</button>
                        <Show when=move || export_done.get()>
                            <p class="v2-auth-success" role="status">"Encrypted key backup ready. Store it somewhere safe."</p>
                        </Show>
                        <button class="v2-btn-primary" disabled=move || busy.get() on:click=on_continue>"Continue to Arcadestr"</button>
                    }.into_any()
                }
            }}
            <p class="v2-auth-live" role="status" aria-live="polite">{move || status.get().unwrap_or_default()}</p>
            {move || error.get().map(|message| view! { <p class="v2-auth-error" role="alert">{message}</p> })}
            <Show when=move || !matches!(step.get(), GoogleStep::Ready { .. })>
                <button class="v2-btn-ghost" disabled=move || busy.get() && !matches!(step.get(), GoogleStep::Authorizing) on:click=move |_| exit()>"Back to sign-in options"</button>
            </Show>
            <Nip49Modal
                show=show_export.into()
                npub=Signal::derive(move || match step.get() {
                    GoogleStep::Ready { npub, .. } => npub,
                    _ => String::new(),
                })
                on_export=Callback::new(move |_| export_done.set(true))
                on_cancel=Callback::new(move |_| show_export.set(false))
            />
        </section>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsBackupStep {
    Idle,
    Connecting,
    Passphrase,
}

/// Settings card: back up the active local account to Google Drive.
#[component]
pub fn GoogleBackupSettingsCard() -> impl IntoView {
    let auth = use_context::<AuthContext>().expect("AuthContext not provided");
    let active_npub = auth.npub;
    let expected_npub = RwSignal::new(None::<String>);
    let step = RwSignal::new(SettingsBackupStep::Idle);
    let busy = RwSignal::new(false);
    let passphrase = RwSignal::new(String::new());
    let confirmation = RwSignal::new(String::new());
    let message = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);

    on_cleanup(move || {
        spawn_local(async {
            let _ = google_backup::disconnect().await;
        });
    });

    let on_connect = move |_| {
        expected_npub.set(active_npub.get_untracked());
        error.set(None);
        message.set(None);
        busy.set(true);
        step.set(SettingsBackupStep::Connecting);
        spawn_local(async move {
            let result = google_backup::connect().await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(_) => step.set(SettingsBackupStep::Passphrase),
                Err(problem) => {
                    error.set(Some(problem));
                    step.set(SettingsBackupStep::Idle);
                }
            }
        });
    };

    let on_cancel = move |_| {
        busy.set(false);
        passphrase.set(String::new());
        confirmation.set(String::new());
        step.set(SettingsBackupStep::Idle);
        spawn_local(async {
            let _ = google_backup::disconnect().await;
        });
    };

    let on_backup = move |_| {
        let Some(npub) = expected_npub.get_untracked() else {
            return;
        };
        let value = passphrase.get_untracked();
        if let Some(problem) = passphrase_problem(&value, Some(&confirmation.get_untracked())) {
            error.set(Some(problem));
            return;
        }
        error.set(None);
        busy.set(true);
        spawn_local(async move {
            let result = google_backup::backup_current_account(value, npub).await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(outcome) => {
                    passphrase.set(String::new());
                    confirmation.set(String::new());
                    step.set(SettingsBackupStep::Idle);
                    let _ = google_backup::disconnect().await;
                    let _ = message.try_set(Some(if outcome.status == "already_backed_up" {
                        "This account is already backed up in Google Drive with that passphrase."
                            .to_string()
                    } else {
                        "Encrypted backup saved to Google Drive.".to_string()
                    }));
                }
                Err(problem) => error.set(Some(problem)),
            }
        });
    };

    view! {
        <section class="v2-settings-card" data-testid="google-backup-settings">
            <header class="v2-settings-card-header">
                <span class="v2-settings-icon material-symbols-outlined" aria-hidden="true">"cloud_done"</span>
                <div><p class="v2-store-kicker">"Google Drive"</p><h2>"Back up to Google Drive"</h2></div>
            </header>
            <p>"Save an encrypted copy of this account's key in a hidden Arcadestr folder in your Google Drive. You can restore it on another device with the same Google account and passphrase. Use a passphrase you already use for other Arcadestr backups to restore them together."</p>
            {move || match step.get() {
                SettingsBackupStep::Idle => view! {
                    <button class="v2-btn-secondary" disabled=move || busy.get() on:click=on_connect>"Connect Google"</button>
                }.into_any(),
                SettingsBackupStep::Connecting => view! {
                    <p class="v2-settings-muted" role="status">"Finish signing in to Google in your browser, then return here."</p>
                    <button class="v2-btn-ghost" on:click=move |_| {
                        spawn_local(async { let _ = google_backup::cancel().await; });
                    }>"Cancel"</button>
                }.into_any(),
                SettingsBackupStep::Passphrase => view! {
                    <label class="v2-settings-field-label">"Backup passphrase (at least 12 characters)"
                        <input class="v2-input v2-settings-field-input" type="password" autocomplete="new-password" bind:value=passphrase />
                    </label>
                    <label class="v2-settings-field-label">"Confirm passphrase"
                        <input class="v2-input v2-settings-field-input" type="password" autocomplete="new-password" bind:value=confirmation />
                    </label>
                    <div class="v2-settings-actions">
                        <button class="v2-btn-primary" disabled=move || busy.get() on:click=on_backup>
                            {move || if busy.get() { "Encrypting and uploading..." } else { "Save backup to Google Drive" }}
                        </button>
                        <button class="v2-btn-ghost" disabled=move || busy.get() on:click=on_cancel>"Cancel"</button>
                    </div>
                }.into_any(),
            }}
            {move || message.get().map(|text| view! { <p class="v2-settings-alert" role="status">{text}</p> })}
            {move || error.get().map(|text| view! { <p class="v2-settings-alert v2-settings-alert-error" role="alert">{text}</p> })}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup(name: Option<&str>) -> FoundBackup {
        FoundBackup {
            file_id: "f".into(),
            npub: "npub1vcq8nv3l2wcjdecvyk0xhqacdwa505fqn6zpqwmwpd6syj3d9l".into(),
            name: name.map(str::to_string),
            picture: Some("https://example.com/a.png".into()),
            created_at: 0,
        }
    }

    #[test]
    fn chooser_labels_fall_back_to_abbreviated_npub() {
        assert_eq!(backup_label(&backup(Some("Main"))), "Main");
        assert_eq!(backup_label(&backup(Some("  "))), "npub1vcq8nv3...6syj3d9l");
        assert_eq!(backup_label(&backup(None)), "npub1vcq8nv3...6syj3d9l");
    }

    #[test]
    fn locked_file_note_counts_other_backups() {
        assert_eq!(locked_files_note(0), None);
        assert!(locked_files_note(1).is_some_and(|n| n.starts_with("1 other backup ")));
        assert!(locked_files_note(3).is_some_and(|n| n.starts_with("3 other backups ")));
    }

    #[test]
    fn chooser_never_loads_backup_avatars() {
        // Loading an avatar URL would contact its host for every listed
        // account; the chooser must use the initial-letter fallback only.
        let source = include_str!("google_backup_ui.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        assert!(!source.contains("backup.picture"));
    }

    #[test]
    fn passphrases_are_never_rendered_into_markup() {
        let source = include_str!("google_backup_ui.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source");
        for rendered in [
            ["{pass", "phrase.get()}"].concat(),
            ["{confir", "mation.get()}"].concat(),
        ] {
            assert!(!source.contains(&rendered), "{rendered}");
        }
        assert!(source.contains(r#"type="password""#));
    }
}
