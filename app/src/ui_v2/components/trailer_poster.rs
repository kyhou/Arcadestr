//! The poster editor of a trailer: the publisher's own image, a frame they
//! pick from the video, or the automatic frame when they set neither.

use arcadestr_core::store_page::{pending_media_id, pending_media_url, StorePageDraft};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::ui_v2::components::blossom_media_upload::{
    discard_staged_ids, pick_poster_file, stage_poster_frame, PendingMediaPreviews, PendingPreview,
};
use crate::ui_v2::components::video_frame::{
    capture_current_frame, frame_readable, use_auto_poster,
};

/// Where a trailer's poster comes from, as the editor shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PosterSource {
    /// Set by the publisher: a hosted URL or a staged file's preview.
    Own(Option<String>),
    /// No poster set; a frame is taken from the video automatically.
    Auto,
    /// No poster set and the video can't be read yet (not uploaded).
    None,
}

/// The address a trailer plays from in the editor: its hosted URL, or for a
/// trailer staged on this device, the desktop's local playback address
/// (empty when the file can't be found).
pub(crate) fn playable_video_url(url: &str, preview: impl Fn(&str) -> Option<String>) -> String {
    if pending_media_id(url).is_some() {
        preview(url).unwrap_or_default()
    } else {
        url.to_string()
    }
}

/// The poster source of a trailer with this thumbnail and playable URL.
pub(crate) fn poster_source(
    thumbnail_url: Option<&str>,
    video_url: &str,
    preview: impl Fn(&str) -> Option<String>,
) -> PosterSource {
    match thumbnail_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) if pending_media_id(url).is_some() => PosterSource::Own(preview(url)),
        Some(url) => PosterSource::Own(Some(url.to_string())),
        None if frame_readable(video_url) => PosterSource::Auto,
        None => PosterSource::None,
    }
}

/// Set a trailer's poster, forgetting the staged file it replaces.
fn set_poster(
    draft: RwSignal<StorePageDraft>,
    input_dirty: RwSignal<bool>,
    publisher_hex: &str,
    item_id: &str,
    poster: Option<String>,
) {
    let mut replaced = None;
    draft.update(|page| {
        if let Some(item) = page
            .content
            .media
            .iter_mut()
            .find(|item| item.id == item_id)
        {
            replaced = item
                .thumbnail_url
                .as_deref()
                .and_then(pending_media_id)
                .map(str::to_string);
            item.thumbnail_url = poster;
        }
    });
    input_dirty.set(true);
    if let Some(staged_id) = replaced {
        let publisher_hex = publisher_hex.to_string();
        spawn_local(async move { discard_staged_ids(&publisher_hex, vec![staged_id]).await });
    }
}

/// Keep a staged poster file on the trailer and its local preview.
fn use_staged_poster(
    draft: RwSignal<StorePageDraft>,
    input_dirty: RwSignal<bool>,
    previews: Option<PendingMediaPreviews>,
    publisher_hex: &str,
    item_id: &str,
    staged_id: String,
    preview: Option<String>,
) {
    if let Some(previews) = previews {
        previews.0.update(|items| {
            items.insert(staged_id.clone(), PendingPreview::Ready(preview));
        });
    }
    set_poster(
        draft,
        input_dirty,
        publisher_hex,
        item_id,
        Some(pending_media_url(&staged_id)),
    );
}

#[component]
pub fn TrailerPosterEditor(
    draft: RwSignal<StorePageDraft>,
    input_dirty: RwSignal<bool>,
    item_id: String,
    video_url: String,
    thumbnail_url: Option<String>,
    publisher_hex: String,
) -> impl IntoView {
    let previews = use_context::<PendingMediaPreviews>();
    let source = poster_source(thumbnail_url.as_deref(), &video_url, |url| {
        previews.and_then(|previews| previews.preview(url))
    });
    let auto =
        (source == PosterSource::Auto).then(|| use_auto_poster(video_url.clone(), item_id.clone()));
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let choosing_frame = RwSignal::new(false);
    let video_ref = NodeRef::<leptos::html::Video>::new();
    let context = StoredValue::new((item_id, publisher_hex));
    let has_own = matches!(source, PosterSource::Own(_));
    let can_pick_frame = frame_readable(&video_url);

    let preview = {
        let source = source.clone();
        move || match &source {
            PosterSource::Own(Some(src)) => Some((src.clone(), "YOUR POSTER")),
            PosterSource::Own(None) => None,
            PosterSource::Auto => auto
                .and_then(|auto| auto.get())
                .map(|frame| (frame, "AUTO FRAME")),
            PosterSource::None => None,
        }
    };
    let help = match &source {
        PosterSource::Own(_) => "Shown before the trailer plays and on the gallery strip.",
        PosterSource::Auto => {
            "No poster set, so a frame from the trailer is used. It is uploaded as the poster when you publish."
        }
        PosterSource::None => {
            "No poster set, and the trailer file can't be found on this device. Upload an image, or add the trailer again."
        }
    };

    let upload = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let (item_id, publisher_hex) = context.get_value();
        spawn_local(async move {
            match pick_poster_file(&publisher_hex).await {
                Ok(Some((staged_id, preview))) => use_staged_poster(
                    draft,
                    input_dirty,
                    previews,
                    &publisher_hex,
                    &item_id,
                    staged_id,
                    preview,
                ),
                Ok(None) => {}
                Err(message) => {
                    let _ = error.try_set(Some(message));
                }
            }
            let _ = busy.try_set(false);
        });
    };
    let use_frame = move |_| {
        if busy.get_untracked() {
            return;
        }
        let Some(video) = video_ref.get_untracked() else {
            return;
        };
        let video: &wasm_bindgen::JsValue = video.unchecked_ref();
        let Some(frame) = capture_current_frame(video) else {
            error.set(Some(
                "This frame can't be read. The video's server may not allow it; upload an image instead.".into(),
            ));
            return;
        };
        busy.set(true);
        error.set(None);
        let (item_id, publisher_hex) = context.get_value();
        spawn_local(async move {
            match stage_poster_frame(&publisher_hex, &frame).await {
                Ok((staged_id, preview)) => {
                    let _ = choosing_frame.try_set(false);
                    use_staged_poster(
                        draft,
                        input_dirty,
                        previews,
                        &publisher_hex,
                        &item_id,
                        staged_id,
                        // The captured frame is its own preview.
                        preview.or(Some(frame)),
                    );
                }
                Err(message) => {
                    let _ = error.try_set(Some(message));
                }
            }
            let _ = busy.try_set(false);
        });
    };
    let clear = move |_| {
        let (item_id, publisher_hex) = context.get_value();
        error.set(None);
        set_poster(draft, input_dirty, &publisher_hex, &item_id, None);
    };

    view! {
        <div class="v2-store-span-all v2-store-poster">
            <div class="v2-store-media-thumb">
                {move || match preview() {
                    Some((src, badge)) => view! {
                        <span class="v2-store-poster-frame">
                            <img src=src alt="Trailer poster" />
                            <span class="v2-store-poster-badge">{badge}</span>
                        </span>
                    }.into_any(),
                    None => view! { <span class="v2-store-media-thumb-pending" aria-hidden="true">"NO POSTER YET"</span> }.into_any(),
                }}
                <div>
                    <strong class="v2-store-poster-title">"Poster"</strong>
                    <p class="v2-store-help">{help}</p>
                </div>
            </div>
            <div class="v2-store-chip-row" role="group" aria-label="Trailer poster">
                <button type="button" class="v2-btn-secondary" disabled=move || busy.get() on:click=upload>"Upload poster"</button>
                <button
                    type="button"
                    class="v2-btn-secondary"
                    disabled=move || busy.get() || !can_pick_frame
                    title=(!can_pick_frame).then_some("The trailer file can't be played right now.")
                    aria-expanded=move || choosing_frame.get().to_string()
                    on:click=move |_| choosing_frame.update(|open| *open = !*open)
                >"Choose a frame"</button>
                {has_own.then(|| view! {
                    <button type="button" class="v2-btn-secondary" disabled=move || busy.get() on:click=clear>"Use automatic frame"</button>
                })}
            </div>
            <Show when=move || choosing_frame.get() && can_pick_frame>
                <div class="v2-store-poster-picker">
                    <video
                        node_ref=video_ref
                        controls
                        muted
                        preload="auto"
                        crossorigin="anonymous"
                        src=video_url.clone()
                    ></video>
                    <p class="v2-store-help">"Pause or scrub to the frame you want, then use it."</p>
                    <div class="v2-store-chip-row">
                        <button type="button" class="v2-btn-secondary" disabled=move || busy.get() on:click=use_frame>"Use this frame"</button>
                        <button type="button" class="v2-btn-secondary" on:click=move |_| choosing_frame.set(false)>"Cancel"</button>
                    </div>
                </div>
            </Show>
            {move || error.get().map(|message| view! { <p class="v2-store-help v2-store-poster-error" role="alert">{message}</p> })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_poster_is_the_publishers_own_else_an_automatic_frame() {
        let hosted = "https://cdn.example.org/trailer.mp4";
        let no_preview = |_: &str| None;
        assert_eq!(
            poster_source(Some("https://cdn.example.org/p.webp"), hosted, no_preview),
            PosterSource::Own(Some("https://cdn.example.org/p.webp".into()))
        );
        assert_eq!(
            poster_source(Some("arcadestr-pending:abc"), hosted, |url: &str| {
                (url == "arcadestr-pending:abc").then(|| "data:image/webp;base64,AA".into())
            }),
            PosterSource::Own(Some("data:image/webp;base64,AA".into()))
        );
        assert_eq!(poster_source(None, hosted, no_preview), PosterSource::Auto);
        assert_eq!(
            poster_source(Some("  "), hosted, no_preview),
            PosterSource::Auto
        );
        // A staged trailer plays locally, so it gets an automatic frame too.
        assert_eq!(
            poster_source(None, "arcadestr-media://localhost/staged/1", no_preview),
            PosterSource::Auto
        );
        // A staged trailer whose file is gone has nothing to read.
        assert_eq!(poster_source(None, "", no_preview), PosterSource::None);
    }

    #[test]
    fn a_staged_trailer_plays_from_this_device() {
        let local = |url: &str| {
            (url == "arcadestr-pending:video")
                .then(|| "arcadestr-media://localhost/staged/video".to_string())
        };
        assert_eq!(
            playable_video_url("arcadestr-pending:video", local),
            "arcadestr-media://localhost/staged/video"
        );
        assert_eq!(playable_video_url("arcadestr-pending:gone", local), "");
        assert_eq!(
            playable_video_url("https://cdn.example.org/t.mp4", local),
            "https://cdn.example.org/t.mp4"
        );
    }
}
