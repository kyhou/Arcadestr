//! The game editor as the buyer's store page.
//!
//! Every region renders with the same components the buyer page uses and is
//! edited where it sits: "Edit" opens that region's fields in place, above
//! its live rendering. Empty regions show what is missing instead of
//! disappearing, and "View as buyer" hides every editing affordance.

use leptos::callback::UnsyncCallback;
use leptos::prelude::*;

use crate::models::GameDetailPresentation;
use crate::ui_v2::components::aria::aria_bool;
use crate::ui_v2::components::store_page_detail::{gallery_media, link_rows};
use crate::ui_v2::components::{
    artwork_state_from_url, ArtworkRole, GameArtwork, StorePageAccessibilityList,
    StorePageDescription, StorePageGallery, StorePageLanguages, StorePageLinkList,
    StorePageRequirements, StorePageSections,
};

/// A part of the store page that is edited in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PageRegion {
    Hero,
    About,
    Details,
    Compatibility,
    Gallery,
    Description,
    Sections,
    Requirements,
    Languages,
    Accessibility,
    Links,
    Price,
    Delivery,
}

impl PageRegion {
    /// Regions in page order, as listed in the outline. Compatibility is
    /// shown on the page but set with the builds, under Delivery.
    pub const OUTLINE: [Self; 12] = [
        Self::Hero,
        Self::About,
        Self::Details,
        Self::Gallery,
        Self::Description,
        Self::Sections,
        Self::Requirements,
        Self::Languages,
        Self::Accessibility,
        Self::Links,
        Self::Price,
        Self::Delivery,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Hero => "Title & cover",
            Self::About => "Summary & tags",
            Self::Details => "Release & credits",
            Self::Compatibility => "Platforms",
            Self::Gallery => "Gallery",
            Self::Description => "Description",
            Self::Sections => "Feature sections",
            Self::Requirements => "System requirements",
            Self::Languages => "Languages",
            Self::Accessibility => "Accessibility",
            Self::Links => "Links",
            Self::Price => "Price & access",
            Self::Delivery => "Delivery & builds",
        }
    }

    pub fn dom_id(self) -> &'static str {
        match self {
            Self::Hero => "page-region-hero",
            Self::About => "page-region-about",
            Self::Details => "page-region-details",
            Self::Compatibility => "page-region-platforms",
            Self::Gallery => "page-region-gallery",
            Self::Description => "page-region-description",
            Self::Sections => "page-region-sections",
            Self::Requirements => "page-region-requirements",
            Self::Languages => "page-region-languages",
            Self::Accessibility => "page-region-accessibility",
            Self::Links => "page-region-links",
            Self::Price => "page-region-price",
            Self::Delivery => "page-region-delivery",
        }
    }

    /// What an empty region asks for, in the publisher's words.
    fn empty_title(self) -> &'static str {
        match self {
            Self::Hero => "Add a title and a cover image",
            Self::About => "Add a one-line summary and tags",
            Self::Details => "Add the release date and who made the game",
            Self::Compatibility => "Choose the platforms in Delivery & builds",
            Self::Gallery => "Add screenshots and trailers",
            Self::Description => "Describe your game",
            Self::Sections => "Add feature sections",
            Self::Requirements => "Add system requirements",
            Self::Languages => "Add supported languages",
            Self::Accessibility => "Add accessibility information",
            Self::Links => "Add official links",
            Self::Price => "Set the price",
            Self::Delivery => "Choose how players get the game",
        }
    }

    fn empty_hint(self) -> &'static str {
        match self {
            Self::Gallery => {
                "Screenshots 1280×720 or larger. The first image is what players see first."
            }
            Self::Description => "The long description under the gallery. Markdown is supported.",
            Self::Sections => "Highlight what makes the game special, each with its own image.",
            Self::Requirements => "Minimum and recommended hardware for each platform.",
            Self::Languages => "Interface, audio and subtitle languages.",
            Self::Accessibility => "Subtitles, remappable controls, colorblind modes and more.",
            Self::Links => "Website, support, community and privacy policy.",
            _ => "Not shown to players until it's filled in.",
        }
    }

    /// The Store Page field groups this region edits.
    pub fn store_groups(self) -> &'static [&'static str] {
        match self {
            Self::Hero | Self::Gallery => &["media"],
            Self::Details => &["basic"],
            Self::Description => &["description"],
            Self::Sections => &["sections"],
            Self::Requirements => &["requirements"],
            Self::Languages => &["languages"],
            Self::Accessibility => &["accessibility"],
            Self::Links => &["links"],
            Self::About | Self::Compatibility | Self::Price | Self::Delivery => &[],
        }
    }

    /// The region that owns a Store Page field group.
    pub fn for_store_group(group: &str) -> Self {
        match group {
            "media" => Self::Gallery,
            "description" => Self::Description,
            "sections" => Self::Sections,
            "requirements" => Self::Requirements,
            "languages" => Self::Languages,
            "accessibility" => Self::Accessibility,
            "links" => Self::Links,
            _ => Self::Details,
        }
    }

    /// Whether this region is set somewhere other than the page itself.
    pub fn opens_settings(self) -> bool {
        matches!(self, Self::Compatibility | Self::Delivery)
    }
}

/// What the page canvas shares between its regions.
#[derive(Clone, Copy)]
pub struct PageCanvasContext {
    pub editing: RwSignal<Option<PageRegion>>,
    pub buyer_view: RwSignal<bool>,
    pub issues: Signal<Vec<(PageRegion, String)>>,
    pub suggestions: Signal<Vec<(PageRegion, String)>>,
    pub editor: UnsyncCallback<PageRegion, AnyView>,
    pub on_open: Callback<PageRegion>,
}

impl PageCanvasContext {
    fn issue(&self, region: PageRegion) -> Option<String> {
        self.issues.with(|issues| {
            issues
                .iter()
                .find(|(owner, _)| *owner == region)
                .map(|(_, message)| message.clone())
        })
    }

    fn suggestion(&self, region: PageRegion) -> Option<String> {
        self.suggestions.with(|items| {
            items
                .iter()
                .find(|(owner, _)| *owner == region)
                .map(|(_, message)| message.clone())
        })
    }
}

/// One editable region: a slim bar with its name, problem and Edit button,
/// the editor in place while open, a placeholder while empty, then the live
/// rendering exactly as buyers get it.
#[component]
fn PageRegionFrame(
    region: PageRegion,
    context: PageCanvasContext,
    #[prop(into)] empty: Signal<bool>,
    children: ChildrenFn,
) -> impl IntoView {
    let editing = context.editing;
    let buyer_view = context.buyer_view;
    let is_editing = move || editing.get() == Some(region);
    let issue = move || context.issue(region);
    let toggle = move || {
        if is_editing() {
            editing.set(None);
        } else {
            context.on_open.run(region);
        }
    };
    let editor_id = format!("{}-editor", region.dom_id());
    let editor_id_for_button = editor_id.clone();
    view! {
        <section
            id=region.dom_id()
            class="v2-page-region"
            class:v2-page-region-editing=is_editing
            class:v2-page-region-attention=move || issue().is_some() && !buyer_view.get()
            class:v2-page-region-buyer=move || buyer_view.get()
            aria-label=region.label()
        >
            <Show when=move || !buyer_view.get()>
                <div class="v2-page-region-bar">
                    <span class="v2-page-region-label">{region.label()}</span>
                    {move || issue().map(|message| view! {
                        <span class="v2-page-region-issue" role="status">
                            <span aria-hidden="true">"! "</span>{message}
                        </span>
                    })}
                    <button
                        type="button"
                        class="v2-page-region-edit"
                        aria-expanded=move || aria_bool(is_editing())
                        aria-controls=editor_id_for_button.clone()
                        aria-label=move || if is_editing() {
                            format!("Done editing {}", region.label())
                        } else if region.opens_settings() {
                            format!("Change in {}", PageRegion::Delivery.label())
                        } else {
                            format!("Edit {}", region.label())
                        }
                        on:click=move |_| toggle()
                    >
                        {move || if is_editing() {
                            "Done"
                        } else if region.opens_settings() {
                            "Change >"
                        } else {
                            "Edit"
                        }}
                    </button>
                </div>
            </Show>
            {
                let editor_id = editor_id.clone();
                move || (is_editing() && !buyer_view.get()).then(|| {
                    // Built untracked: the editor's own fields react to the
                    // draft; rebuilding it on every keystroke would drop focus.
                    let editor = untrack(|| context.editor.run(region));
                    view! { <div id=editor_id.clone() class="v2-page-region-editor">{editor}</div> }
                })
            }
            {move || (empty.get() && !buyer_view.get() && !is_editing()).then(|| view! {
                <button type="button" class="v2-page-region-ghost" on:click=move |_| context.on_open.run(region)>
                    <strong>{region.empty_title()}</strong>
                    <span>{context.suggestion(region).unwrap_or_else(|| region.empty_hint().to_string())}</span>
                </button>
            })}
            {children()}
        </section>
    }
}

/// The main column of the store page, editable region by region.
#[component]
pub fn PublishPageCanvas(
    context: PageCanvasContext,
    #[prop(into)] title: Signal<String>,
    #[prop(into)] summary: Signal<String>,
    #[prop(into)] tags: Signal<Vec<String>>,
    #[prop(into)] presentation: Signal<GameDetailPresentation>,
    #[prop(into)] platforms: Signal<Vec<String>>,
    #[prop(into)] version: Signal<String>,
    #[prop(into)] publisher_label: Signal<String>,
) -> impl IntoView {
    let buyer_view = context.buyer_view;
    let display_title = move || {
        let value = title.get();
        if value.trim().is_empty() {
            "Untitled game".to_string()
        } else {
            value.trim().to_string()
        }
    };
    let chips = move || {
        let values = presentation.with(|page| {
            page.genres
                .iter()
                .chain(page.features.iter())
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
        });
        if values.is_empty() {
            tags.get()
        } else {
            values
        }
    };
    let about_empty = Signal::derive(move || summary.get().trim().is_empty() && chips().is_empty());
    let gallery_empty =
        Signal::derive(move || presentation.with(|page| gallery_media(&page.media).is_empty()));
    let description_empty =
        Signal::derive(move || presentation.with(|page| page.description_html.is_none()));
    let sections_empty = Signal::derive(move || presentation.with(|page| page.sections.is_empty()));
    let requirements_empty =
        Signal::derive(move || presentation.with(|page| page.requirements.is_empty()));
    let languages_empty =
        Signal::derive(move || presentation.with(|page| page.languages.is_empty()));
    let accessibility_empty = Signal::derive(move || {
        presentation.with(|page| {
            !page.accessibility.iter().any(|entry| {
                entry.supported
                    || entry
                        .notes
                        .as_deref()
                        .is_some_and(|notes| !notes.trim().is_empty())
            })
        })
    });
    let links_empty = Signal::derive(move || {
        presentation.with(|page| link_rows(&page.links).iter().all(|(_, url)| url.is_none()))
    });
    let platforms_empty = Signal::derive(move || platforms.with(Vec::is_empty));

    view! {
        <div class="v2-page-canvas" class:v2-page-canvas-buyer=move || buyer_view.get()>
            <div class="v2-page-toolbar" role="group" aria-label="Page mode">
                <p class="v2-page-toolbar-note">{move || if buyer_view.get() {
                    "This is exactly what players will see."
                } else {
                    "This is your store page. Select Edit on any part to change it."
                }}</p>
                <div class="v2-page-mode">
                    <button type="button" aria-pressed=move || aria_bool(!buyer_view.get()) on:click=move |_| buyer_view.set(false)>"Edit"</button>
                    <button type="button" aria-pressed=move || aria_bool(buyer_view.get()) on:click=move |_| { context.editing.set(None); buyer_view.set(true); }>"View as buyer"</button>
                </div>
            </div>

            <PageRegionFrame region=PageRegion::Hero context=context empty=Signal::derive(move || title.get().trim().is_empty())>
                <header class="v2-detail-hero">
                    {move || {
                        let url = presentation.with(|page| {
                            page.media
                                .iter()
                                .find(|item| item.role == "hero")
                                .or_else(|| page.media.iter().find(|item| item.role == "capsule"))
                                .map(|item| item.url.clone())
                        });
                        view! { <GameArtwork title=display_title() state=artwork_state_from_url(url) role=ArtworkRole::Hero /> }
                    }}
                    <div class="v2-detail-hero-shade" aria-hidden="true"></div>
                    <h1 class="v2-detail-title">{display_title}</h1>
                </header>
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::About context=context empty=about_empty>
                {move || (!about_empty.get()).then(|| view! {
                    <section class="v2-detail-section v2-detail-about">
                        <p class="v2-store-kicker">"About"</p>
                        <p>{move || summary.get()}</p>
                        <div class="v2-detail-tags">
                            {move || chips().into_iter().map(|chip| view! { <span class="v2-chip">{chip}</span> }).collect_view()}
                        </div>
                    </section>
                })}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Compatibility context=context empty=platforms_empty>
                {move || (!platforms_empty.get()).then(|| view! {
                    <section class="v2-detail-section">
                        <p class="v2-store-kicker">"Compatibility"</p>
                        <div class="v2-detail-compatibility">
                            {move || platforms.get().into_iter().map(|platform| view! { <span class="v2-chip">{platform}</span> }).collect_view()}
                        </div>
                    </section>
                })}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Details context=context empty=Signal::derive(|| false)>
                <section class="v2-detail-section">
                    <p class="v2-store-kicker">"Release info"</p>
                    <p class="v2-detail-release-info">{move || {
                        let mut values = vec![presentation
                            .with(|page| page.release_date.clone())
                            .unwrap_or_else(|| "Release date not set".to_string())];
                        let version = version.get();
                        if !version.trim().is_empty() {
                            values.push(format!("Version {}", version.trim()));
                        }
                        values.join(" · ")
                    }}</p>
                </section>
                <section class="v2-detail-section">
                    <p class="v2-store-kicker">"Developer"</p>
                    <div class="v2-detail-seller-identity">
                        {move || {
                            let display = presentation
                                .with(|page| page.developer.clone().or_else(|| page.publisher.clone()))
                                .unwrap_or_else(|| publisher_label.get());
                            view! {
                                <div class="v2-detail-seller-avatar">{display.chars().next().unwrap_or('?').to_string()}</div>
                                <div><h3>{display}</h3></div>
                            }
                        }}
                    </div>
                </section>
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Gallery context=context empty=gallery_empty>
                {move || view! { <StorePageGallery media=presentation.with(|page| page.media.clone()) /> }}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Description context=context empty=description_empty>
                {move || view! { <StorePageDescription html=presentation.with(|page| page.description_html.clone()) preview=true /> }}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Sections context=context empty=sections_empty>
                {move || presentation.with(|page| {
                    let sections = page.sections.clone();
                    let media = page.media.clone();
                    view! { <StorePageSections sections=sections media=media preview=true /> }
                })}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Requirements context=context empty=requirements_empty>
                {move || view! { <StorePageRequirements requirements=presentation.with(|page| page.requirements.clone()) /> }}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Languages context=context empty=languages_empty>
                {move || view! { <StorePageLanguages languages=presentation.with(|page| page.languages.clone()) /> }}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Accessibility context=context empty=accessibility_empty>
                {move || view! { <StorePageAccessibilityList entries=presentation.with(|page| page.accessibility.clone()) /> }}
            </PageRegionFrame>

            <PageRegionFrame region=PageRegion::Links context=context empty=links_empty>
                {move || view! { <StorePageLinkList links=presentation.with(|page| page.links.clone()) preview=true /> }}
            </PageRegionFrame>
        </div>
    }
}

/// The buy panel beside the page: what players pay and how they get the
/// game. Price is edited in place; delivery opens its settings.
#[component]
pub fn PublishBuyPanel(
    context: PageCanvasContext,
    #[prop(into)] price: Signal<String>,
    #[prop(into)] price_note: Signal<String>,
    #[prop(into)] action: Signal<String>,
    #[prop(into)] delivery: Signal<String>,
) -> impl IntoView {
    view! {
        <div class="v2-page-buy">
            <PageRegionFrame region=PageRegion::Price context=context empty=Signal::derive(|| false)>
                <section class="v2-detail-buy-panel v2-page-buy-panel">
                    <p class="v2-store-kicker">"Access"</p>
                    <p class="v2-page-price">{move || price.get()}</p>
                    <button type="button" class="v2-btn-primary v2-page-buy-action" disabled=true title="Players buy here once the game is published">{move || action.get()}</button>
                    <p class="v2-detail-access-note">{move || price_note.get()}</p>
                </section>
            </PageRegionFrame>
            <PageRegionFrame region=PageRegion::Delivery context=context empty=Signal::derive(|| false)>
                <p class="v2-page-delivery"><span class="v2-store-kicker">"How players get it"</span>{move || delivery.get()}</p>
            </PageRegionFrame>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_store_page_group_has_one_owning_region() {
        for group in [
            "basic",
            "media",
            "description",
            "sections",
            "requirements",
            "languages",
            "accessibility",
            "links",
        ] {
            let region = PageRegion::for_store_group(group);
            assert!(
                region.store_groups().contains(&group),
                "{group} is owned by {region:?}, which doesn't edit it"
            );
        }
    }

    #[test]
    fn outline_lists_each_region_once_with_a_unique_anchor() {
        let mut ids = PageRegion::OUTLINE
            .iter()
            .map(|region| region.dom_id())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), PageRegion::OUTLINE.len());
    }

    #[test]
    fn only_build_settings_leave_the_page() {
        let leaving = PageRegion::OUTLINE
            .iter()
            .copied()
            .filter(|region| region.opens_settings())
            .collect::<Vec<_>>();
        assert_eq!(leaving, [PageRegion::Delivery]);
        assert!(PageRegion::Compatibility.opens_settings());
    }
}
