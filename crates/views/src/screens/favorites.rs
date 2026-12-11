use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Render, ScrollHandle, SharedString, Window, div};
use i18n::t;
use music::Track;
use state::{FavoriteSong, Favorites, Playback, Sonora};
use ui::{
    ActiveTheme as _, Label, Listing as _, Menu, MenuItem, Scrollbar, TableDelegate, TableEvent,
    TableState, runtime,
};

use crate::chrome::{Searchable, Tool, Toolbar, Tooled};
use crate::shared::blend::Joined;
use crate::shared::hero::{HeroMetaStrip, PageHero};
use crate::shared::page::Page;
use crate::shared::stage::Stage;
use crate::shared::tracks::{FAVORITES_COLUMNS, TrackSource};

struct FavoriteTracks(Entity<Favorites>);

impl crate::shared::tracks::Tracks for FavoriteTracks {
    fn tracks<'a>(&self, cx: &'a App) -> Joined<'a, Track> {
        self.0.read(cx).listed().into()
    }

    fn is_loading(&self, cx: &App) -> bool {
        !self.0.read(cx).is_loaded()
    }
}

/// The songs liked on every streaming provider, newest first, each naming its provider beside
/// its album. A song of the provider signed in now plays among the others of it shown here, and
/// one of another provider plays once the session has switched there.
pub(crate) struct FavoritesView {
    favorites: Entity<Favorites>,
    playback: Entity<Playback>,
    scrollbar: Entity<Scrollbar>,
    table: Entity<TableState<TrackSource>>,
    toolbar: Entity<Toolbar>,
}

impl FavoritesView {
    pub(crate) fn new(
        favorites: Entity<Favorites>,
        playback: Entity<Playback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let width = Page::table_width(window, cx);
        let id = cx.entity_id();
        let scrollbar = cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id));
        let table = cx.new(|cx| {
            let menu = cx.new(|_| Scrollbar::inset().watching(id));
            crate::shared::tracks::follow_downloads(cx);
            let own = favorites.clone();
            let source = TrackSource::new(
                FAVORITES_COLUMNS,
                FavoriteTracks(favorites.clone()),
                playback.clone(),
                menu,
                cx,
            )
            .with_own_menu(move |rows, cx| own_menu(&own, rows, cx))
            .table(cx.weak_entity());
            TableState::new(TableDelegate::new(source, width, cx), cx).follow(&scrollbar, cx)
        });

        let chrome = crate::chrome::Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        cx.observe(&favorites, |this, _, cx| {
            this.table.rebuild(cx);
            cx.notify();
        })
        .detach();
        cx.observe(&playback, |this, _, cx| {
            this.table.refresh(cx);
            cx.notify();
        })
        .detach();
        let session = Sonora::global(cx).session.clone();
        cx.observe(&session, |this, _, cx| {
            this.table.refresh(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&table, |this, _, event, cx| match event {
            TableEvent::DoubleClicked(display) => this.play(*display, cx),
            TableEvent::Activated(display) => this.play_or_toggle(*display, cx),
            TableEvent::Removed => this.remove_picked(cx),
            _ => {}
        })
        .detach();

        let toolbar = Toolbar::searchable(&cx.entity(), cx);
        Self {
            favorites,
            playback,
            scrollbar,
            table,
            toolbar,
        }
    }

    /// Plays the song on display row `display`. One of the library of the provider signed in
    /// now starts a queue of the library songs of that provider the list shows, in its order;
    /// any other waits for its provider, see `Favorites::play`.
    fn play(&mut self, display: usize, cx: &mut Context<Self>) {
        let current = Sonora::global(cx).session.read(cx).provider_slug();
        let (queued, start, elsewhere) = {
            let state = self.table.read(cx);
            let delegate = state.delegate();
            let picked = delegate.row(display);
            let entries = self.favorites.read(cx).entries();
            let Some(entry) = entries.get(picked) else {
                return;
            };
            let here = |index: usize| {
                entries.get(index).and_then(|entry| match &entry.song {
                    FavoriteSong::Desktop(track) if Some(entry.provider.as_str()) == current => {
                        Some(track)
                    }
                    _ => None,
                })
            };
            match here(picked) {
                Some(_) => {
                    let mut start = None;
                    let mut queued = Vec::new();
                    for &row in delegate.kept() {
                        let Some(track) = here(row) else {
                            continue;
                        };
                        if row == picked {
                            start = Some(queued.len());
                        }
                        queued.push(track.clone());
                    }
                    (queued, start, None)
                }
                None => (
                    Vec::new(),
                    None,
                    entry.key().map(|key| (entry.provider.clone(), key)),
                ),
            }
        };
        if let Some((provider, key)) = elsewhere {
            self.favorites
                .update(cx, |favorites, cx| favorites.play(&provider, &key, cx));
            return;
        }
        let Some(start) = start else {
            return;
        };
        let unreachable = queued
            .get(start)
            .and_then(|track| self.playback.read(cx).unreachable_reason(track, cx));
        if unreachable.is_some() || !queued[start].playable {
            return;
        }
        self.playback
            .update(cx, |playback, cx| playback.start(queued, start, None, cx));
    }

    /// Pauses or resumes when the row is the song already playing, and plays it otherwise.
    fn play_or_toggle(&mut self, display: usize, cx: &mut Context<Self>) {
        let playing = {
            let row = self.table.read(cx).delegate().row(display);
            let current = Sonora::global(cx).session.read(cx).provider_slug();
            let now = self
                .playback
                .read(cx)
                .track()
                .and_then(|track| track.id.clone());
            self.favorites
                .read(cx)
                .entries()
                .get(row)
                .is_some_and(|entry| match &entry.song {
                    FavoriteSong::Desktop(track) => {
                        Some(entry.provider.as_str()) == current && now.is_some() && track.id == now
                    }
                    FavoriteSong::Phone(_) => false,
                })
        };
        match playing {
            true => self
                .playback
                .update(cx, |playback, cx| playback.toggle_play(cx)),
            false => self.play(display, cx),
        }
    }

    fn remove_picked(&mut self, cx: &mut Context<Self>) {
        let rows = self.table.read(cx).delegate().picked();
        remove(&self.favorites, &rows, cx);
        self.table.update(cx, |table, cx| {
            table.delegate_mut().clear_selection();
            cx.notify();
        });
    }

    fn note(&self, cx: &App) -> Option<SharedString> {
        let favorites = self.favorites.read(cx);
        match () {
            _ if !favorites.is_loaded() => None,
            _ if self.table.row_count(cx) > 0 => None,
            _ if self.table.filtering(cx) => Some(t!("library-no-matches")),
            _ => Some(t!("favorites-empty")),
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let (count, duration) = {
            let entries = self.favorites.read(cx).entries();
            let duration: std::time::Duration = entries.iter().map(|entry| entry.duration()).sum();
            (entries.len(), duration)
        };
        let mut strip = HeroMetaStrip::new().text(t!("count-songs", count = count));
        if !duration.is_zero() {
            strip = strip.text(runtime(duration));
        }

        PageHero::new("favorites-hero", t!("nav-favorites"))
            .fallback("icons/heart.svg")
            .accent()
            .when(Stage::shown(cx), PageHero::shadowed)
            .eyebrow(t!("kind-playlist"))
            .meta(strip)
            .into_any_element()
    }
}

/// The keys of the entries on source rows `rows`, by provider.
fn keys(favorites: &Entity<Favorites>, rows: &[usize], cx: &App) -> Vec<(String, String)> {
    let entries = favorites.read(cx).entries();
    rows.iter()
        .filter_map(|&row| entries.get(row))
        .filter_map(|entry| Some((entry.provider.clone(), entry.key()?)))
        .collect()
}

fn remove(favorites: &Entity<Favorites>, rows: &[usize], cx: &mut App) {
    let keys = keys(favorites, rows, cx);
    if keys.is_empty() {
        return;
    }
    favorites.update(cx, |favorites, cx| favorites.remove(&keys, cx));
}

/// The menu of rows the shared one cannot act on: any row that is not a library song of the
/// provider signed in now. It plays a lone row the way the list does, and takes the rows out of
/// the favorites. `None` leaves rows that all are such songs to the shared menu.
fn own_menu(favorites: &Entity<Favorites>, rows: &[usize], cx: &App) -> Option<Menu> {
    let current = Sonora::global(cx).session.read(cx).provider_slug();
    let entries = favorites.read(cx).entries();
    let shared = rows.iter().all(|&row| {
        entries.get(row).is_some_and(|entry| {
            Some(entry.provider.as_str()) == current
                && matches!(entry.song, FavoriteSong::Desktop(_))
        })
    });
    if shared {
        return None;
    }
    let picked = keys(favorites, rows, cx);
    let mut menu = Menu::new("favorites-menu");
    if let [(provider, key)] = picked.as_slice() {
        let (provider, key) = (provider.clone(), key.clone());
        let favorites = favorites.clone();
        menu = menu.item(
            MenuItem::new("play-favorite", t!("common-play"))
                .icon("icons/play.svg")
                .on_click(move |_, _, cx| {
                    favorites.update(cx, |favorites, cx| favorites.play(&provider, &key, cx));
                }),
        );
    }
    let favorites = favorites.clone();
    let rows = rows.to_vec();
    Some(
        menu.item(
            MenuItem::new("remove-favorite", t!("menu-remove-from-library"))
                .icon("icons/heart-off.svg")
                .on_click(move |_, _, cx| remove(&favorites, &rows, cx)),
        ),
    )
}

impl Render for FavoritesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inset = cx.theme().metrics.inset;
        let note = self.note(cx);
        let page = Page::new("favorites-page", &self.scrollbar)
            .pt(inset)
            .pb(inset)
            .child(Stage::new(self.header(cx), &self.scrollbar).accent())
            .table(&self.table)
            .when_some(note, |this, note| {
                this.child(Label::new(note).vacant().status("favorites-empty"))
            });

        div().size_full().child(page)
    }
}

impl Searchable for FavoritesView {
    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        self.table.set_query(query, cx);
        cx.notify();
    }

    fn hint() -> SharedString {
        "filter-favorites-page".into()
    }
}

impl Tooled for FavoritesView {
    fn toolbar(&self) -> Entity<Toolbar> {
        self.toolbar.clone()
    }

    fn tools(&self, _cx: &App) -> Vec<Tool> {
        Vec::new()
    }
}
