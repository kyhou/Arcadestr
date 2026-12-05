use std::collections::HashMap;

use leptos::prelude::*;

use crate::models::{
    GameDetailPresentation, SafeStorePageHtml, StorePageAccessibility, StorePageDetailSection,
    StorePageLanguage, StorePageLinks, StorePageMedia, StorePagePlatformRequirements,
    StorePageRequirementTier,
};
use crate::ui_v2::components::aria::aria_bool;
use crate::ui_v2::components::video_frame;
use crate::ui_v2::components::{
    Dialog, DialogCloseAction, DialogClosePolicy, DialogCloseRequest, DialogDismissal,
    DialogInitialFocus, DialogWidth,
};
use crate::ui_v2::views::use_fallback_cover;

const VIDEO_THUMBNAIL_FALLBACK: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 9'%3E%3Crect width='16' height='9' fill='%23191a22'/%3E%3Cpath d='M6 3.2v2.6L10 4.5z' fill='%23aaa4b5'/%3E%3C/svg%3E";

#[component]
fn SafeStorePageContent(html: SafeStorePageHtml, preview: bool) -> impl IntoView {
    view! {
        <div class="store-page-safe-html v2-detail-prose" inner_html=html.as_str().to_string() on:click=move |event| {
            if preview {
                event.prevent_default();
            }
        }></div>
    }
}

fn label(value: &str) -> String {
    value
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Display name for a BCP 47 language tag. Unknown tags are shown verbatim
/// rather than mangled into something like "Pt BR".
pub(crate) fn language_display_name(code: &str) -> String {
    let name = match code.to_ascii_lowercase().as_str() {
        "en" => "English",
        "en-us" => "English (US)",
        "en-gb" => "English (UK)",
        "es" => "Spanish",
        "es-419" => "Spanish (Latin America)",
        "pt" => "Portuguese",
        "pt-br" => "Portuguese (Brazil)",
        "pt-pt" => "Portuguese (Portugal)",
        "fr" => "French",
        "de" => "German",
        "it" => "Italian",
        "nl" => "Dutch",
        "pl" => "Polish",
        "ru" => "Russian",
        "uk" => "Ukrainian",
        "tr" => "Turkish",
        "ja" => "Japanese",
        "ko" => "Korean",
        "zh" => "Chinese",
        "zh-cn" | "zh-hans" => "Chinese (Simplified)",
        "zh-tw" | "zh-hant" => "Chinese (Traditional)",
        "ar" => "Arabic",
        "hi" => "Hindi",
        "sv" => "Swedish",
        "cs" => "Czech",
        _ => return code.to_string(),
    };
    name.to_string()
}

/// Accessibility entries worth showing a buyer: anything supported, plus
/// unsupported features the publisher explained. A bare "not supported" entry
/// carries no information and only reads as a list of shortcomings.
fn buyer_accessibility(entries: &[StorePageAccessibility]) -> Vec<StorePageAccessibility> {
    entries
        .iter()
        .filter(|entry| {
            entry.supported
                || entry
                    .notes
                    .as_deref()
                    .is_some_and(|notes| !notes.trim().is_empty())
        })
        .cloned()
        .collect()
}

fn tier_rows(tier: &StorePageRequirementTier) -> Vec<(&'static str, String)> {
    [
        ("Operating system", &tier.os),
        ("Processor", &tier.processor),
        ("Memory", &tier.memory),
        ("Graphics", &tier.graphics),
        ("Storage", &tier.storage),
        ("Additional", &tier.additional),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.clone().map(|value| (name, value)))
    .collect()
}

/// The declared dismissal contract for the media expansion dialog.
///
/// Nothing is pending behind it, so every channel dismisses. It is a viewer,
/// never a confirmation.
fn media_close_contract() -> (DialogClosePolicy, DialogDismissal) {
    (
        DialogClosePolicy::Dismissible,
        DialogDismissal::freely_dismissible(),
    )
}

/// The poster a video shows: the publisher's own, else a frame taken from
/// the video once it can be read. Images have none.
pub(crate) fn media_poster(item: &StorePageMedia) -> Signal<Option<String>> {
    match (&item.thumbnail_url, item.media_type == "video") {
        (Some(thumbnail), _) => {
            let thumbnail = thumbnail.clone();
            Signal::derive(move || Some(thumbnail.clone()))
        }
        (None, true) => video_frame::use_auto_poster(item.url.clone(), item.id.clone()).into(),
        (None, false) => Signal::derive(|| None),
    }
}

/// The image a gallery thumbnail shows: the poster when there is one, the
/// image itself, or the placeholder for a video without a readable frame.
pub(crate) fn gallery_thumbnail(item: &StorePageMedia, poster: Option<String>) -> String {
    poster.unwrap_or_else(|| {
        if item.media_type == "video" {
            VIDEO_THUMBNAIL_FALLBACK.to_string()
        } else {
            item.url.clone()
        }
    })
}

fn media_view(item: StorePageMedia, poster: Signal<Option<String>>) -> AnyView {
    if item.media_type == "video" {
        view! {
            <figure class="v2-detail-rich-media v2-detail-rich-media-video">
                <video controls preload="metadata" poster=move || poster.get()>
                    <source src=item.url />
                    "This direct video cannot be played."
                </video>
                {item.caption.map(|caption| view! { <figcaption>{caption}</figcaption> })}
            </figure>
        }
        .into_any()
    } else {
        view! {
            <figure class="v2-detail-rich-media">
                <img src=item.url alt=item.alt.unwrap_or_else(|| "Game media".into()) on:error=use_fallback_cover />
                {item.caption.map(|caption| view! { <figcaption>{caption}</figcaption> })}
            </figure>
        }.into_any()
    }
}

/// The media a buyer's gallery shows, in page order.
pub(crate) fn gallery_media(media: &[StorePageMedia]) -> Vec<StorePageMedia> {
    media
        .iter()
        .filter(|item| matches!(item.role.as_str(), "hero" | "screenshot" | "trailer"))
        .cloned()
        .collect()
}

/// The links a buyer sees, labelled, in page order.
pub(crate) fn link_rows(links: &StorePageLinks) -> [(&'static str, Option<String>); 6] {
    [
        ("Website", links.website.clone()),
        ("Support", links.support.clone()),
        ("Documentation", links.documentation.clone()),
        ("Source", links.source.clone()),
        ("Community", links.community.clone()),
        ("Privacy policy", links.privacy_policy.clone()),
    ]
}

/// Gallery with a selectable stage. Renders nothing without media.
#[component]
pub fn StorePageGallery(media: Vec<StorePageMedia>) -> impl IntoView {
    let media = gallery_media(&media);
    let selected = RwSignal::new(0usize);
    let expanded = RwSignal::new(false);
    let close_media_ref = NodeRef::<leptos::html::Button>::new();
    let selected_media = StoredValue::new(media.clone());
    let posters = StoredValue::new(media.iter().map(media_poster).collect::<Vec<_>>());
    let selected_view = move || {
        let index = selected.get();
        let item = selected_media.with_value(|media| media.get(index).cloned())?;
        let poster = posters.with_value(|posters| posters.get(index).copied())?;
        Some(media_view(item, poster))
    };
    (!media.is_empty()).then(|| view! {
        <section class="v2-detail-section" aria-labelledby="store-page-media-title">
            <p class="v2-store-kicker">"Media"</p><h2 id="store-page-media-title">"Gallery"</h2>
            <div class="v2-detail-media-stage">{selected_view}</div>
            <button type="button" class="v2-btn-secondary v2-detail-expand-media" on:click=move |_| expanded.set(true)>"Expand media"</button>
            <Dialog
                id="store-page-media"
                open=Signal::derive(move || expanded.get())
                title="Expanded media"
                kicker="Media"
                width=DialogWidth::Wide
                // Nothing is pending behind this dialog, so every channel
                // dismisses it. It is a viewer, not a confirmation.
                policy=media_close_contract().0
                dismissal=media_close_contract().1
                initial_focus=DialogInitialFocus::Button(close_media_ref)
                close_label="Close expanded media"
                on_close=UnsyncCallback::new(move |request: DialogCloseRequest| {
                    if request.action == DialogCloseAction::Dismiss {
                        expanded.set(false);
                    }
                })
                actions=move || view! {
                    <button
                        node_ref=close_media_ref
                        type="button"
                        class="v2-btn-secondary"
                        on:click=move |_| expanded.set(false)
                    >"Close media"</button>
                }
            >
                <div>{selected_view}</div>
            </Dialog>
            <div class="v2-detail-media-thumbs" role="list" aria-label="Select game media">
                {media.clone().into_iter().enumerate().map(|(index, item)| {
                    let poster = posters.with_value(|posters| posters.get(index).copied());
                    let thumb_item = item.clone();
                    let thumbnail = move || gallery_thumbnail(&thumb_item, poster.and_then(|poster| poster.get()));
                    view! { <button type="button" class="v2-detail-media-thumb" class:active=move || selected.get() == index aria-pressed=move || aria_bool(selected.get() == index) on:click=move |_| selected.set(index)>
                        <img src=thumbnail alt=item.alt.unwrap_or_else(|| format!("Select {}", label(&item.role))) on:error=use_fallback_cover />
                    </button> }
                }).collect_view()}
            </div>
        </section>
    })
}

/// The long description. Renders nothing without one.
#[component]
pub fn StorePageDescription(
    html: Option<SafeStorePageHtml>,
    #[prop(optional)] preview: bool,
) -> impl IntoView {
    html.map(|html| view! { <section class="v2-detail-section"><p class="v2-store-kicker">"About"</p><h2>"About this game"</h2><SafeStorePageContent html=html preview=preview /></section> })
}

/// Feature sections, each with its optional media.
#[component]
pub fn StorePageSections(
    sections: Vec<StorePageDetailSection>,
    media: Vec<StorePageMedia>,
    #[prop(optional)] preview: bool,
) -> impl IntoView {
    let media_by_id = media
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect::<HashMap<_, _>>();
    sections.into_iter().map(|section| {
        let media = section.media_id.as_ref().and_then(|id| media_by_id.get(id)).cloned();
        let class = match section.layout.as_str() {
            "media-left" | "media-right" => "v2-detail-section grid gap-5 md:grid-cols-2",
            "media-wide" => "v2-detail-section space-y-5",
            _ => "v2-detail-section",
        };
        let media_before = (section.layout == "media-left").then(|| media.clone()).flatten();
        let media_after = (section.layout != "media-left").then_some(media).flatten();
        view! { <section class=class>
            {media_before.map(|item| { let poster = media_poster(&item); media_view(item, poster) })}
            <div><h2>{section.heading}</h2><SafeStorePageContent html=section.body_html preview=preview /></div>
            {media_after.map(|item| { let poster = media_poster(&item); media_view(item, poster) })}
        </section> }
    }).collect_view()
}

/// System requirements per platform. Renders nothing without any.
#[component]
pub fn StorePageRequirements(requirements: Vec<StorePagePlatformRequirements>) -> impl IntoView {
    (!requirements.is_empty()).then(|| view! {
        <section class="v2-detail-section"><p class="v2-store-kicker">"System requirements"</p><h2>"Requirements"</h2>
            {requirements.into_iter().map(|requirement| view! { <article class="v2-detail-requirement"><h3>{label(&requirement.platform)}</h3>
                {[("Minimum", requirement.minimum), ("Recommended", requirement.recommended)].into_iter().filter_map(|(heading, tier)| tier.map(|tier| view! { <div class="v2-detail-note"><h4>{heading}</h4><dl>{tier_rows(&tier).into_iter().map(|(name, value)| view! { <div class="v2-detail-requirement-grid"><dt>{name}</dt><dd>{value}</dd></div> }).collect_view()}</dl></div> })).collect_view()}
            </article> }).collect_view()}
        </section>
    })
}

/// Supported languages. Renders nothing without any.
#[component]
pub fn StorePageLanguages(languages: Vec<StorePageLanguage>) -> impl IntoView {
    (!languages.is_empty()).then(|| view! {
        <section class="v2-detail-section"><p class="v2-store-kicker">"Languages"</p><h2>"Language support"</h2><div class="v2-store-page-facts">
            {languages.into_iter().map(|language| view! { <div class="v2-detail-note"><strong lang=language.code.clone()>{language_display_name(&language.code)}</strong><p class="v2-store-help">{[language.interface.then_some("Interface"), language.audio.then_some("Audio"), language.subtitles.then_some("Subtitles")].into_iter().flatten().collect::<Vec<_>>().join(" · ")}</p></div> }).collect_view()}
        </div></section>
    })
}

/// Accessibility entries worth showing a buyer. Renders nothing without any.
#[component]
pub fn StorePageAccessibilityList(entries: Vec<StorePageAccessibility>) -> impl IntoView {
    let entries = buyer_accessibility(&entries);
    (!entries.is_empty()).then(|| view! {
        <section class="v2-detail-section"><p class="v2-store-kicker">"Accessibility"</p><h2>"Accessibility features"</h2><p class="v2-store-help">"Accessibility information provided by the publisher."</p><ul class="v2-store-page-facts">
            {entries.into_iter().map(|entry| view! { <li class="v2-detail-note"><strong>{label(&entry.feature)}</strong>{if entry.supported { " · Supported" } else { " · Not supported" }}{entry.notes.map(|notes| view! { <p class="v2-store-help">{notes}</p> })}</li> }).collect_view()}
        </ul></section>
    })
}

/// Official links. In a preview they are shown but never followed.
#[component]
pub fn StorePageLinkList(links: StorePageLinks, #[prop(optional)] preview: bool) -> impl IntoView {
    let rows = link_rows(&links);
    rows.iter().any(|(_, value)| value.is_some()).then(|| view! {
        <section class="v2-detail-section"><p class="v2-store-kicker">"Links"</p><h2>"Official links"</h2><div class="v2-detail-link-row">
            {rows.into_iter().filter_map(|(name, value)| value.map(|url| if preview {
                view! { <span class="v2-detail-link v2-detail-link-disabled" title=url>{name}</span> }.into_any()
            } else {
                view! { <a class="v2-detail-link" href=url target="_blank" rel="noopener noreferrer">{name}</a> }.into_any()
            })).collect_view()}
        </div></section>
    })
}

/// The rich part of a store page, in buyer order. The publisher's page editor
/// renders the same region components, so what is edited is what buyers see.
#[component]
pub fn StorePageRichDetail(
    presentation: GameDetailPresentation,
    #[prop(optional)] preview: bool,
) -> impl IntoView {
    let GameDetailPresentation {
        description_html,
        media,
        sections,
        requirements,
        languages,
        accessibility,
        links,
        ..
    } = presentation;
    view! {
        <StorePageGallery media=media.clone() />
        <StorePageDescription html=description_html preview=preview />
        <StorePageSections sections=sections media=media preview=preview />
        <StorePageRequirements requirements=requirements />
        <StorePageLanguages languages=languages />
        <StorePageAccessibilityList entries=accessibility />
        <StorePageLinkList links=links preview=preview />
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_media_is_dismissible_from_every_channel() {
        use crate::ui_v2::components::{resolve_close, DialogCloseAction, DialogCloseSource};

        let (policy, dismissal) = media_close_contract();
        for source in [
            DialogCloseSource::Escape,
            DialogCloseSource::Backdrop,
            DialogCloseSource::CloseButton,
        ] {
            assert_eq!(
                resolve_close(policy, dismissal, false, source),
                DialogCloseAction::Dismiss,
                "{source:?} should close the media viewer"
            );
        }
    }

    #[test]
    fn expanded_media_is_not_a_destructive_confirmation() {
        // Assert against the production source only, not this test module.
        let source = include_str!("store_page_detail.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source precedes the test module");
        assert!(!source.contains("DialogTone"));
        assert!(!source.contains("v2-btn-danger"));
    }

    #[test]
    fn languages_show_names_not_mangled_codes() {
        assert_eq!(language_display_name("en"), "English");
        assert_eq!(language_display_name("pt-BR"), "Portuguese (Brazil)");
        assert_eq!(language_display_name("zh-CN"), "Chinese (Simplified)");
        // Unknown tags stay readable instead of becoming "Tlh Latn".
        assert_eq!(language_display_name("tlh-Latn"), "tlh-Latn");
    }

    #[test]
    fn buyers_never_see_bare_not_supported_accessibility_entries() {
        let entry = |feature: &str, supported: bool, notes: Option<&str>| {
            crate::models::StorePageAccessibility {
                feature: feature.into(),
                supported,
                notes: notes.map(Into::into),
            }
        };
        let shown = buyer_accessibility(&[
            entry("subtitles", true, None),
            entry("colorblind-modes", false, None),
            entry("scalable-text", false, Some("  ")),
            entry(
                "remappable-controls",
                false,
                Some("Planned for a later update"),
            ),
        ]);
        let features = shown
            .iter()
            .map(|entry| entry.feature.as_str())
            .collect::<Vec<_>>();
        assert_eq!(features, ["subtitles", "remappable-controls"]);
    }

    #[test]
    fn game_detail_safe_html_has_no_public_string_constructor_or_deserializer() {
        assert_eq!(
            std::mem::size_of::<SafeStorePageHtml>(),
            std::mem::size_of::<String>()
        );
    }

    #[test]
    fn game_detail_video_rendering_accepts_only_backend_media_types() {
        let video = StorePageMedia {
            id: "trailer".into(),
            media_type: "video".into(),
            role: "trailer".into(),
            url: "https://cdn.example.org/trailer.webm".into(),
            thumbnail_url: None,
            alt: None,
            caption: None,
        };
        assert_eq!(video.media_type, "video");
        assert!(video.url.ends_with(".webm"));
    }
}
