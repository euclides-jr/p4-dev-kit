use alloc::{format, rc::Rc, string::String, vec::Vec};
use core::cell::RefCell;

use slint::{ComponentHandle as _, Weak};

use crate::music_library::{self, Category, Error, Listing, PAGE_SIZE, Page, Playback};

use super::{LibraryRow, PlayerScreen};

pub(super) struct LibraryUi(Rc<RefCell<Browser>>);

struct View {
    listing: Listing,
    title: String,
    offset: usize,
}

struct Browser {
    screen: Weak<PlayerScreen>,
    history: Vec<View>,
    category: Category,
    request_id: u32,
    page: Option<Page>,
    playable_folders: u8,
    starting_playback: bool,
}

impl LibraryUi {
    pub(super) fn new(screen: &PlayerScreen) -> Self {
        let browser = Rc::new(RefCell::new(Browser {
            screen: screen.as_weak(),
            history: Vec::new(),
            category: Category::Albums,
            request_id: 0,
            page: None,
            playable_folders: 0,
            starting_playback: false,
        }));

        if music_library::configuration_error().is_some() {
            browser.borrow_mut().select_category(Category::Albums);
        } else {
            screen.set_library_status("Waiting for Wi-Fi…".into());
        }
        let category = Rc::clone(&browser);
        screen.on_library_select_category(move |index| {
            if let Some(category_id) = usize::try_from(index)
                .ok()
                .and_then(|i| Category::ALL.get(i))
            {
                category.borrow_mut().select_category(*category_id);
            }
        });
        let row = Rc::clone(&browser);
        screen.on_library_select_row(move |index| {
            if let Ok(index) = usize::try_from(index) {
                row.borrow_mut().select_row(index);
            }
        });
        let play = Rc::clone(&browser);
        screen.on_library_play_row(move |index| {
            if let Ok(index) = usize::try_from(index) {
                play.borrow_mut().play_row(index);
            }
        });
        let back = Rc::clone(&browser);
        screen.on_library_back(move || back.borrow_mut().back());
        let next = Rc::clone(&browser);
        screen.on_library_next(move || next.borrow_mut().next());
        let previous = Rc::clone(&browser);
        screen.on_library_previous(move || previous.borrow_mut().previous());
        let retry = Rc::clone(&browser);
        screen.on_library_retry(move || retry.borrow_mut().load());
        Self(browser)
    }

    pub(super) fn open(&self) {
        let mut browser = self.0.borrow_mut();
        if browser.history.is_empty() {
            browser.select_category(Category::Albums);
        }
    }

    pub(super) fn update(&self) {
        let reply = music_library::take_reply();
        let folders = music_library::take_playable_folders();
        let playback = music_library::take_play_reply();
        if reply.is_none() && folders.is_none() && playback.is_none() {
            return;
        }
        let mut browser = self.0.borrow_mut();
        let Some(screen) = browser.screen.upgrade() else {
            return;
        };
        if let Some((id, reply)) = reply
            && id == browser.request_id
        {
            browser.show_page(&screen, reply);
        }
        if let Some((id, playable)) = folders
            && id == browser.request_id
        {
            browser.playable_folders = playable;
            browser.render_rows(&screen);
        }
        if let Some(result) = playback {
            browser.starting_playback = false;
            screen.set_library_starting_playback(false);
            let status = match result {
                Ok(()) => "Playing on P4",
                Err(Error::AccessDenied) => "Token needs queue read and control access",
                Err(Error::Http(_)) => "Music Assistant could not start playback",
                Err(error) => error.message(),
            };
            screen.set_library_play_status(status.into());
        }
    }
}

impl Browser {
    fn show_page(&mut self, screen: &PlayerScreen, reply: Result<Page, Error>) {
        let page = match reply {
            Ok(page) => page,
            Err(error) => {
                screen.set_library_status(error.message().into());
                screen.set_library_can_retry(error.can_retry());
                return;
            }
        };
        let Some(view) = self.history.last() else {
            return;
        };
        screen.set_library_status(if page.items.is_empty() {
            "No items here".into()
        } else {
            "".into()
        });
        screen.set_library_has_next(page.has_next);
        if view.offset != 0 || page.has_next {
            screen.set_library_page(format!("Page {}", view.offset / PAGE_SIZE + 1).into());
        }
        self.page = Some(page);
        self.render_rows(screen);
    }

    fn render_rows(&self, screen: &PlayerScreen) {
        let Some(page) = &self.page else {
            return;
        };
        let rows: Vec<_> = page
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| LibraryRow {
                title: item.name.as_str().into(),
                subtitle: item.subtitle.as_str().into(),
                openable: item.destination.is_some(),
                playable: item.track_uri.is_some() || self.folder_is_playable(index),
            })
            .collect();
        screen.set_library_items(rows.as_slice().into());
    }

    fn folder_is_playable(&self, index: usize) -> bool {
        index < PAGE_SIZE && self.playable_folders & (1 << index) != 0
    }

    fn select_category(&mut self, category: Category) {
        if self.category == category && self.history.len() == 1 && self.page.is_some() {
            return;
        }
        self.history.clear();
        self.category = category;
        self.history.push(View {
            listing: Listing::Library(category),
            title: if category == Category::Folders {
                "Folders"
            } else {
                "Library"
            }
            .into(),
            offset: 0,
        });
        self.load();
    }

    fn select_row(&mut self, index: usize) {
        let Some(item) = self.page.as_ref().and_then(|page| page.items.get(index)) else {
            return;
        };
        if let Some(listing) = item.destination.clone() {
            self.history.push(View {
                listing,
                title: item.name.clone(),
                offset: 0,
            });
            self.load();
        } else {
            self.play_row(index);
        }
    }

    fn play_row(&mut self, index: usize) {
        if self.starting_playback {
            return;
        }
        let Some(item) = self.page.as_ref().and_then(|page| page.items.get(index)) else {
            return;
        };
        let target = if let Some(uri) = &item.track_uri {
            Playback::Track(uri.clone())
        } else if let Some(Listing::Folder(path)) = &item.destination
            && self.folder_is_playable(index)
        {
            Playback::Folder(path.clone())
        } else {
            return;
        };
        let Some(screen) = self.screen.upgrade() else {
            return;
        };
        self.starting_playback = true;
        screen.set_library_starting_playback(true);
        screen.set_library_play_status("Starting playback…".into());
        music_library::play(target);
    }

    fn back(&mut self) {
        if self.history.len() > 1 {
            self.history.pop();
            self.load();
        }
    }

    fn next(&mut self) {
        if self.page.as_ref().is_some_and(|page| page.has_next)
            && let Some(view) = self.history.last_mut()
        {
            view.offset = view.offset.saturating_add(PAGE_SIZE);
            self.load();
        }
    }

    fn previous(&mut self) {
        if let Some(view) = self.history.last_mut()
            && view.offset != 0
        {
            view.offset = view.offset.saturating_sub(PAGE_SIZE);
            self.load();
        }
    }

    fn load(&mut self) {
        let Some(view) = self.history.last() else {
            return;
        };
        let Some(screen) = self.screen.upgrade() else {
            return;
        };
        self.request_id = self.request_id.wrapping_add(1);
        self.page = None;
        self.playable_folders = 0;
        if !self.starting_playback {
            screen.set_library_play_status("".into());
        }
        screen.set_library_title(view.title.as_str().into());
        screen.set_library_category(self.category as i32);
        screen.set_library_at_root(self.history.len() == 1);
        screen.set_library_items(Default::default());
        screen.set_library_has_previous(view.offset > 0);
        screen.set_library_has_next(false);
        screen.set_library_can_retry(false);
        screen.set_library_page(if view.offset > 0 {
            format!("Page {}", view.offset / PAGE_SIZE + 1).into()
        } else {
            "".into()
        });
        if let Some(error) = music_library::configuration_error() {
            screen.set_library_status(error.message().into());
            return;
        }
        screen.set_library_status("Loading library…".into());
        music_library::request(self.request_id, view.listing.clone(), view.offset);
    }
}
