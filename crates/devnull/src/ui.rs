use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, TimeZone, Timelike, Utc,
};
use devnull_api::{
    event_line, Achievements, Activity, ActivityCell, ApiError, Badge, ChatThread, Client, Commit,
    CommitImage, CommitTranslation, ConversationSummary, CurrentUser, Embed, Guild, GuildLabel,
    HotTopic, JoinedGuild, Lane, LinkPreview, MentionSuggestions, Message, MessageImage,
    MessageReaction, ModerationHistory, Notification, Organization, Poll, Profile, RemoteCandidate,
    RemotesSettings, SearchResults, Streaks, ThreadRef, TranslationLanguage, Upload, User,
    UserPreview,
};
use relm4::adw;
use relm4::adw::prelude::{AdwDialogExt, AlertDialogExt};
use relm4::gtk;
use relm4::gtk::gio::prelude::*;
use relm4::gtk::glib;
use relm4::gtk::pango;
use relm4::gtk::prelude::*;
use relm4::Sender;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::app::{AppMsg, ConnectionsKind, Nav, ProfileFeed, SettingsTab};
use crate::body;
use crate::emoji;
use crate::images;
use crate::prefs::{EventThemeChoice, Theme};

pub use crate::body::body_markup;

pub struct FeedCtx {
    pub sender: Sender<AppMsg>,
    pub pasteis_mode: bool,
    pub me_id: Option<String>,
    pub me_username: Option<String>,
    pub stars: HashMap<String, (bool, i64)>,
    pub pasteis: HashMap<String, i64>,
    pub expanded: HashSet<String>,
    /// Search and commit ancestors join posts on one line. The log and profile keep each post as its own stub.
    pub connected: bool,
    /// Dashed gray from the composer into the first log avatar.
    pub join_staged: bool,
    /// Mouse hover dims other commits. `None` on the focused commit page.
    pub hover: Option<Rc<Cell<bool>>>,
    pub automatic_translation: bool,
    pub translations: HashMap<String, CommitTranslation>,
    pub showing_original: HashSet<String>,
    pub requested_translation: HashSet<String>,
    pub translation_loading: HashSet<String>,
    /// Insert Who to follow after this commit index when the aside is hidden.
    pub who_to_follow_after: Option<usize>,
    pub suggested: Vec<User>,
    pub following: HashSet<String>,
    pub user_card: Option<Rc<UserCard>>,
    /// Organization ids and handles the signed-in person can post as.
    pub org_ids: Vec<String>,
    /// Remotes are on for this account — enables Send in Remotes.
    pub remotes_on: bool,
    /// Guild handle when the open board can be moderated (pin / unpin).
    pub guild_moderate: Option<String>,
    /// Currently pinned board commit id, when viewing a guild board.
    pub guild_pinned_id: Option<String>,
    /// Pastéis left to give today, shown on the award tooltip.
    pub pasteis_remaining: Option<i64>,
    /// Profile timezone, or the computer's, for the pastel reset tooltip.
    pub timezone: Option<String>,
}

#[derive(Clone, Default)]
pub struct NotifGroup {
    pub open: bool,
    pub items: Vec<Notification>,
    pub cursor: Option<String>,
    pub loading: bool,
    pub failed: bool,
}

pub struct ThreadState<'a> {
    pub nested: &'a HashMap<String, Vec<Commit>>,
    pub expanded: &'a HashSet<String>,
    pub replying_to: Option<&'a str>,
    pub composer: &'a gtk::Box,
}

#[derive(Clone, Copy)]
pub struct CommitChrome {
    pub depth: u8,
    pub focused: bool,
    pub last: bool,
    pub grouped: bool,
    pub connected: bool,
    pub terminator: bool,
    pub dashed_in: bool,
    /// First sibling in this thread so the dashed elbow branches off the parent spine.
    pub first: bool,
    /// Nested replies are open under this row, so the spine continues to the bottom.
    pub spine: bool,
    pub parent_rgb: Option<(f64, f64, f64)>,
}

impl Default for CommitChrome {
    fn default() -> Self {
        Self {
            depth: 0,
            focused: false,
            last: false,
            grouped: false,
            connected: false,
            terminator: true,
            dashed_in: false,
            first: false,
            spine: false,
            parent_rgb: None,
        }
    }
}

impl CommitChrome {
    fn commit_kind(self, has_previous: bool) -> RailKind {
        RailKind::Commit {
            incoming: (self.connected && has_previous) || self.dashed_in,
            terminator: self.terminator,
            dashed_in: self.dashed_in,
            reply_tail: self.spine && self.terminator,
        }
    }
}

pub fn pointer(widget: &impl WidgetExt) {
    widget.set_cursor_from_name(Some("pointer"));
}

pub fn clear_box(box_: &gtk::Box) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
}

fn open_thread_on_click(row: &gtk::ListBoxRow, sender: Sender<AppMsg>, reference: ThreadRef) {
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let sender = sender.clone();
        let reference = reference.clone();
        click.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            sender.emit(AppMsg::OpenThread(reference.clone()));
        });
    }
    row.add_controller(click);
    row.connect_activate(move |_| {
        sender.emit(AppMsg::OpenThread(reference.clone()));
    });
}

#[derive(Default)]
struct FeedHover {
    commit: Option<String>,
    author: Option<String>,
    period: Option<String>,
    leave: Option<glib::SourceId>,
}

fn feed_hover(list: &gtk::ListBox) -> Rc<RefCell<FeedHover>> {
    thread_local! {
        static MAP: RefCell<HashMap<usize, Rc<RefCell<FeedHover>>>> = RefCell::new(HashMap::new());
    }
    let key = list.as_ptr() as usize;
    MAP.with(|map| {
        map.borrow_mut()
            .entry(key)
            .or_insert_with(|| Rc::new(RefCell::new(FeedHover::default())))
            .clone()
    })
}

fn enclosing_list(widget: &impl IsA<gtk::Widget>) -> Option<gtk::ListBox> {
    let mut current = widget.upcast_ref::<gtk::Widget>().parent()?;
    loop {
        if let Ok(list) = current.clone().downcast::<gtk::ListBox>() {
            return Some(list);
        }
        current = current.parent()?;
    }
}

fn is_mouse_hover(controller: &impl gtk::prelude::EventControllerExt) -> bool {
    controller
        .current_event()
        .and_then(|event| event.device())
        .map(|device| {
            matches!(
                device.source(),
                gtk::gdk::InputSource::Mouse | gtk::gdk::InputSource::Touchpad
            )
        })
        .unwrap_or(true)
}

#[cfg(test)]
fn hover_row_lit(
    author_hover: Option<&str>,
    commit_hover: Option<&str>,
    row_author: Option<&str>,
    row_thread: &str,
) -> bool {
    if let Some(author) = author_hover {
        row_author == Some(author)
    } else {
        commit_hover == Some(row_thread)
    }
}

fn apply_feed_hover(list: &gtk::ListBox, hover: &FeedHover) {
    let dimming = hover.author.is_some() || hover.commit.is_some();
    if dimming {
        list.add_css_class("dn-dimming");
    } else {
        list.remove_css_class("dn-dimming");
    }
    let mut child = list.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        let Ok(row) = widget.downcast::<gtk::ListBoxRow>() else {
            continue;
        };
        if !row.has_css_class("dn-commit") {
            continue;
        }
        let lit = if let Some(author) = &hover.author {
            row.has_css_class(&format!("dn-author-{author}"))
        } else if let Some(id) = &hover.commit {
            row.has_css_class(&format!("dn-thread-{id}"))
        } else {
            false
        };
        if lit {
            row.add_css_class("dn-lit");
        } else {
            row.remove_css_class("dn-lit");
        }
        let hit = hover
            .period
            .as_deref()
            .is_some_and(|period| row.has_css_class(&period_class(period)));
        if hit {
            row.add_css_class("dn-period-hit");
        } else {
            row.remove_css_class("dn-period-hit");
        }
    }
}

pub fn try_remove_source(id: glib::SourceId) {
    // timeout_add_local_once already drops the source when it fires. glib 0.22
    // panics if we remove that id again.
    unsafe {
        let _ = glib::ffi::g_source_remove(id.as_raw());
    }
}

pub fn clear_feed_hover(list: &gtk::ListBox) {
    let state = feed_hover(list);
    if let Some(id) = state.borrow_mut().leave.take() {
        try_remove_source(id);
    }
    let mut hover = state.borrow_mut();
    hover.commit = None;
    hover.author = None;
    hover.period = None;
    apply_feed_hover(list, &hover);
}

fn cancel_leave(state: &Rc<RefCell<FeedHover>>) {
    if let Some(id) = state.borrow_mut().leave.take() {
        try_remove_source(id);
    }
}

fn bind_commit_hover(row: &gtk::ListBoxRow, thread_id: String, enabled: Rc<Cell<bool>>) {
    let motion = gtk::EventControllerMotion::new();
    {
        let row = row.clone();
        let thread_id = thread_id.clone();
        let enabled = enabled.clone();
        motion.connect_enter(move |controller, _, _| {
            if !enabled.get() || !is_mouse_hover(controller) {
                return;
            }
            let Some(list) = enclosing_list(&row) else {
                return;
            };
            let state = feed_hover(&list);
            cancel_leave(&state);
            state.borrow_mut().commit = Some(thread_id.clone());
            apply_feed_hover(&list, &state.borrow());
        });
    }
    {
        let row = row.clone();
        motion.connect_leave(move |_| {
            if !enabled.get() {
                return;
            }
            let Some(list) = enclosing_list(&row) else {
                return;
            };
            let state = feed_hover(&list);
            cancel_leave(&state);
            let state_leave = state.clone();
            let list_leave = list.clone();
            state.borrow_mut().leave = Some(glib::timeout_add_local_once(
                Duration::from_millis(150),
                move || {
                    state_leave.borrow_mut().leave = None;
                    state_leave.borrow_mut().commit = None;
                    apply_feed_hover(&list_leave, &state_leave.borrow());
                },
            ));
        });
    }
    row.add_controller(motion);
}

fn bind_author_hover(widget: &impl IsA<gtk::Widget>, author_id: &str, enabled: Rc<Cell<bool>>) {
    let motion = gtk::EventControllerMotion::new();
    let widget = widget.upcast_ref::<gtk::Widget>().clone();
    {
        let widget = widget.clone();
        let author_id = author_id.to_owned();
        let enabled = enabled.clone();
        motion.connect_enter(move |controller, _, _| {
            if !enabled.get() || !is_mouse_hover(controller) {
                return;
            }
            let Some(list) = enclosing_list(&widget) else {
                return;
            };
            let state = feed_hover(&list);
            cancel_leave(&state);
            state.borrow_mut().author = Some(author_id.clone());
            apply_feed_hover(&list, &state.borrow());
        });
    }
    {
        let widget = widget.clone();
        motion.connect_leave(move |_| {
            if !enabled.get() {
                return;
            }
            let Some(list) = enclosing_list(&widget) else {
                return;
            };
            let state = feed_hover(&list);
            state.borrow_mut().author = None;
            apply_feed_hover(&list, &state.borrow());
        });
    }
    widget.add_controller(motion);
}

const USER_CARD_OPEN_MS: u64 = 450;
const USER_CARD_CLOSE_MS: u64 = 200;

pub struct UserCard {
    popover: gtk::Popover,
    body: gtk::Box,
    show: Rc<RefCell<Option<glib::SourceId>>>,
    hide: Rc<RefCell<Option<glib::SourceId>>>,
    current: Rc<RefCell<Option<String>>>,
    pointer: Rc<Cell<bool>>,
    menu_open: Rc<Cell<bool>>,
    remotes: Cell<bool>,
    cache: Rc<RefCell<HashMap<String, UserPreview>>>,
}

impl UserCard {
    pub fn new() -> Rc<Self> {
        let popover = gtk::Popover::new();
        popover.add_css_class("dn-user-card");
        popover.set_autohide(false);
        popover.set_has_arrow(false);
        popover.set_position(gtk::PositionType::Bottom);
        popover.set_size_request(304, -1);
        popover.set_can_focus(false);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.add_css_class("dn-user-card-body");
        popover.set_child(Some(&body));
        let card = Rc::new(Self {
            popover: popover.clone(),
            body,
            show: Rc::new(RefCell::new(None)),
            hide: Rc::new(RefCell::new(None)),
            current: Rc::new(RefCell::new(None)),
            pointer: Rc::new(Cell::new(false)),
            menu_open: Rc::new(Cell::new(false)),
            remotes: Cell::new(false),
            cache: Rc::new(RefCell::new(HashMap::new())),
        });
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter({
            let card = card.clone();
            move |controller, _, _| {
                if is_mouse_hover(controller) {
                    card.pointer.set(true);
                    card.cancel_hide();
                }
            }
        });
        motion.connect_leave({
            let card = card.clone();
            move |_| {
                card.pointer.set(false);
                card.schedule_hide();
            }
        });
        popover.add_controller(motion);
        card
    }

    pub fn bind(
        self: &Rc<Self>,
        widget: &impl IsA<gtk::Widget>,
        user: &User,
        sender: Sender<AppMsg>,
        me_id: Option<String>,
    ) {
        if user.username.trim().is_empty() {
            return;
        }
        let widget = widget.upcast_ref::<gtk::Widget>().clone();
        let user = user.clone();
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter({
            let card = self.clone();
            let widget = widget.clone();
            let user = user.clone();
            let sender = sender.clone();
            let me_id = me_id.clone();
            move |controller, _, _| {
                if !is_mouse_hover(controller) {
                    return;
                }
                card.pointer.set(true);
                if card.cached(&user.username).is_none() {
                    sender.emit(AppMsg::PreviewUser(user.username.clone()));
                }
                card.schedule_show(widget.clone(), user.clone(), sender.clone(), me_id.clone());
            }
        });
        motion.connect_leave({
            let card = self.clone();
            move |_| {
                card.pointer.set(false);
                card.schedule_hide();
            }
        });
        widget.add_controller(motion);
    }

    pub fn insert(&self, preview: UserPreview) {
        self.cache
            .borrow_mut()
            .insert(UserPreview::key(preview.username()), preview);
    }

    pub fn cached(&self, username: &str) -> Option<UserPreview> {
        self.cache
            .borrow()
            .get(&UserPreview::key(username))
            .cloned()
    }

    pub fn patch(&self, username: &str, patch: impl FnOnce(&mut UserPreview)) {
        if let Some(preview) = self.cache.borrow_mut().get_mut(&UserPreview::key(username)) {
            patch(preview);
        }
    }

    pub fn set_remotes(&self, on: bool) {
        self.remotes.set(on);
    }

    pub fn showing(&self) -> Option<String> {
        self.current.borrow().clone()
    }

    pub fn apply(&self, preview: &UserPreview, me_id: Option<&str>, sender: &Sender<AppMsg>) {
        if self.showing().as_deref() != Some(preview.username())
            && self
                .showing()
                .as_deref()
                .is_none_or(|name| !name.eq_ignore_ascii_case(preview.username()))
        {
            return;
        }
        self.fill(&preview.user, Some(preview), me_id, sender);
    }

    pub fn refresh(&self, me_id: Option<&str>, sender: &Sender<AppMsg>) {
        let Some(username) = self.showing() else {
            return;
        };
        let Some(preview) = self.cached(&username) else {
            return;
        };
        self.fill(&preview.user, Some(&preview), me_id, sender);
    }

    pub fn dismiss(&self) {
        Self::cancel(&self.show);
        Self::cancel(&self.hide);
        self.current.replace(None);
        if self.popover.is_visible() {
            self.popover.popdown();
        }
        if self.popover.parent().is_some() {
            self.popover.unparent();
        }
    }

    pub fn clear(&self) {
        self.dismiss();
        self.cache.borrow_mut().clear();
    }

    fn schedule_show(
        self: &Rc<Self>,
        over: gtk::Widget,
        user: User,
        sender: Sender<AppMsg>,
        me_id: Option<String>,
    ) {
        self.cancel_hide();
        if self
            .showing()
            .is_some_and(|name| name.eq_ignore_ascii_case(&user.username))
            && self.popover.is_visible()
        {
            return;
        }
        Self::cancel(&self.show);
        let card = self.clone();
        *self.show.borrow_mut() = Some(glib::timeout_add_local_once(
            Duration::from_millis(USER_CARD_OPEN_MS),
            move || {
                card.show.borrow_mut().take();
                card.present(&over, &user, me_id.as_deref(), &sender);
            },
        ));
    }

    fn schedule_hide(&self) {
        Self::cancel(&self.show);
        if self.menu_open.get() || self.pointer.get() || !self.popover.is_visible() {
            return;
        }
        Self::cancel(&self.hide);
        let popover = self.popover.clone();
        let current = self.current.clone();
        let hide = self.hide.clone();
        *self.hide.borrow_mut() = Some(glib::timeout_add_local_once(
            Duration::from_millis(USER_CARD_CLOSE_MS),
            move || {
                hide.borrow_mut().take();
                current.replace(None);
                popover.popdown();
                if popover.parent().is_some() {
                    popover.unparent();
                }
            },
        ));
    }

    fn cancel_hide(&self) {
        Self::cancel(&self.hide);
    }

    fn cancel(slot: &RefCell<Option<glib::SourceId>>) {
        if let Some(id) = slot.borrow_mut().take() {
            try_remove_source(id);
        }
    }

    fn present(
        &self,
        over: &gtk::Widget,
        user: &User,
        me_id: Option<&str>,
        sender: &Sender<AppMsg>,
    ) {
        if let Some(parent) = self.popover.parent() {
            if parent != *over {
                self.popover.unparent();
                self.popover.set_parent(over);
            }
        } else {
            self.popover.set_parent(over);
        }
        *self.current.borrow_mut() = Some(user.username.clone());
        let preview = self.cached(&user.username);
        self.fill(user, preview.as_ref(), me_id, sender);
        self.popover.popup();
    }

    fn fill(
        &self,
        user: &User,
        preview: Option<&UserPreview>,
        me_id: Option<&str>,
        sender: &Sender<AppMsg>,
    ) {
        while let Some(child) = self.body.first_child() {
            self.body.remove(&child);
        }
        let own = me_id.is_some_and(|id| id == user.id);
        let unavailable = preview.is_some_and(|preview| preview.is_unavailable);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.set_valign(gtk::Align::Start);
        let avatar = gtk::Button::new();
        avatar.add_css_class("flat");
        avatar.add_css_class("dn-user-card-avatar");
        pointer(&avatar);
        avatar.set_child(Some(&avatar_widget(Some(user), 56, true)));
        let username = user.username.clone();
        let profile_sender = sender.clone();
        let card_dismiss = self.popover.clone();
        avatar.connect_clicked(move |_| {
            card_dismiss.popdown();
            profile_sender.emit(AppMsg::OpenProfile(username.clone()));
        });
        header.append(&avatar);
        if !own {
            let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            actions.set_halign(gtk::Align::End);
            actions.set_hexpand(true);
            actions.set_valign(gtk::Align::Start);
            if let Some(preview) = preview.filter(|preview| !preview.is_unavailable) {
                actions.append(&user_card_safety_menu(
                    preview,
                    self.remotes.get(),
                    sender.clone(),
                    self.menu_open.clone(),
                ));
                actions.append(&user_card_follow_button(preview, sender.clone()));
            }
            header.append(&actions);
        }
        self.body.append(&header);

        let name = gtk::Label::new(Some(user.display_name()));
        name.add_css_class("dn-user-card-name");
        name.set_xalign(0.0);
        name.set_wrap(true);
        name.set_max_width_chars(28);
        self.body.append(&name);

        let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        handle_row.set_valign(gtk::Align::Center);
        let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
        handle.add_css_class("dn-handle");
        handle.set_xalign(0.0);
        handle.set_ellipsize(pango::EllipsizeMode::End);
        handle_row.append(&handle);
        if preview.is_some_and(|preview| preview.follows_you) {
            let chip = gtk::Label::new(Some("Follows you"));
            chip.add_css_class("dn-profile-chip");
            handle_row.append(&chip);
        }
        if preview.is_some_and(|preview| preview.is_muting) {
            let chip = gtk::Label::new(Some("Muted"));
            chip.add_css_class("dn-profile-chip");
            handle_row.append(&chip);
        }
        self.body.append(&handle_row);

        if unavailable {
            let message = gtk::Label::new(Some(&if preview
                .is_some_and(|preview| preview.is_blocking)
            {
                format!("You blocked @{}.", user.username)
            } else {
                "This profile is unavailable.".into()
            }));
            message.add_css_class("dn-muted");
            message.set_xalign(0.0);
            message.set_wrap(true);
            self.body.append(&message);
            return;
        }

        if let Some(bio) = user.bio.as_deref().filter(|bio| !bio.is_empty()) {
            let line = gtk::Label::new(Some(bio));
            line.add_css_class("dn-user-card-bio");
            line.set_xalign(0.0);
            line.set_wrap(true);
            line.set_lines(4);
            line.set_ellipsize(pango::EllipsizeMode::End);
            self.body.append(&line);
        }

        if let Some(preview) = preview {
            self.body
                .append(&user_card_counts(&preview.user, sender.clone()));
        }

        if let Some(url) = user.live_url() {
            self.body.append(&user_card_live(user, url, sender.clone()));
        }
    }
}

pub fn preview_follow_label(following: bool, follows_you: bool) -> &'static str {
    if following {
        "Following"
    } else if follows_you {
        "Follow back"
    } else {
        "Follow"
    }
}

fn bind_user_preview(widget: &impl IsA<gtk::Widget>, user: &User, ctx: &FeedCtx) {
    if user.is_organization() {
        return;
    }
    if let Some(card) = &ctx.user_card {
        card.bind(widget, user, ctx.sender.clone(), ctx.me_id.clone());
    }
}

fn emit_open_author_handle(sender: &Sender<AppMsg>, handle: String, organization: bool) {
    if organization {
        sender.emit(AppMsg::OpenOrganization(handle));
    } else {
        sender.emit(AppMsg::OpenProfile(handle));
    }
}

fn user_card_follow_button(preview: &UserPreview, sender: Sender<AppMsg>) -> gtk::Button {
    let following = preview.is_following;
    let label = preview_follow_label(following, preview.follows_you);
    let follow = gtk::Button::with_label(label);
    follow.add_css_class("dn-follow-btn");
    follow.add_css_class("dn-user-card-follow");
    pointer(&follow);
    if following {
        follow.add_css_class("dn-outline-btn");
        follow.add_css_class("dn-unfollow");
        let button = follow.clone();
        let hover = gtk::EventControllerMotion::new();
        hover.connect_enter(move |_, _, _| button.set_label("Unfollow"));
        let button = follow.clone();
        let restore = label.to_owned();
        hover.connect_leave(move |_| button.set_label(&restore));
        follow.add_controller(hover);
    } else {
        follow.add_css_class("suggested-action");
    }
    let username = preview.user.username.clone();
    follow.connect_clicked(move |_| {
        sender.emit(AppMsg::FollowUser(username.clone(), !following));
    });
    follow
}

fn user_card_safety_menu(
    preview: &UserPreview,
    remotes: bool,
    sender: Sender<AppMsg>,
    menu_open: Rc<Cell<bool>>,
) -> gtk::MenuButton {
    let more = gtk::MenuButton::new();
    more.add_css_class("flat");
    more.add_css_class("dn-icon-btn");
    more.set_icon_name("dn-ellipsis-symbolic");
    more.set_tooltip_text(Some("More"));
    more.set_always_show_arrow(false);
    more.set_has_frame(false);
    pointer(&more);
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list.add_css_class("dn-user-card-menu");
    let username = preview.user.username.clone();
    if remotes {
        let remote = gtk::Button::new();
        remote.add_css_class("flat");
        remote.add_css_class("dn-aside-menu-item");
        let remote_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        remote_row.append(&named_icon("dn-messages-square-symbolic", 16));
        let remote_copy = gtk::Label::new(Some(&format!("Remote @{}", preview.user.username)));
        remote_copy.set_xalign(0.0);
        remote_row.append(&remote_copy);
        remote.set_child(Some(&remote_row));
        pointer(&remote);
        let remote_name = username.clone();
        let remote_sender = sender.clone();
        let remote_pop = popover.clone();
        remote.connect_clicked(move |_| {
            remote_pop.popdown();
            remote_sender.emit(AppMsg::StartRemote(remote_name.clone()));
        });
        list.append(&remote);
        list.append(&menu_separator());
    }
    let mute_label = if preview.is_muting {
        format!("Unmute @{}", preview.user.username)
    } else {
        format!("Mute @{}", preview.user.username)
    };
    let mute = gtk::Button::new();
    mute.add_css_class("flat");
    mute.add_css_class("dn-aside-menu-item");
    let mute_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    mute_row.append(&named_icon("dn-volume-x-symbolic", 16));
    let mute_copy = gtk::Label::new(Some(&mute_label));
    mute_copy.set_xalign(0.0);
    mute_row.append(&mute_copy);
    mute.set_child(Some(&mute_row));
    pointer(&mute);
    let muting = preview.is_muting;
    let mute_name = username.clone();
    let mute_sender = sender.clone();
    let mute_pop = popover.clone();
    mute.connect_clicked(move |_| {
        mute_pop.popdown();
        if muting {
            mute_sender.emit(AppMsg::Unmute(mute_name.clone()));
        } else {
            mute_sender.emit(AppMsg::MuteUser(mute_name.clone()));
        }
    });
    list.append(&mute);
    let blocking = preview.is_blocking;
    let block_label = if blocking {
        format!("Unblock @{}", preview.user.username)
    } else {
        format!("Block @{}", preview.user.username)
    };
    let block = gtk::Button::new();
    block.add_css_class("flat");
    block.add_css_class("dn-aside-menu-item");
    let block_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    block_row.append(&named_icon("dn-ban-symbolic", 16));
    let block_copy = gtk::Label::new(Some(&block_label));
    block_copy.set_xalign(0.0);
    block_row.append(&block_copy);
    block.set_child(Some(&block_row));
    pointer(&block);
    let block_name = username;
    let block_sender = sender;
    let block_pop = popover.clone();
    block.connect_clicked(move |_| {
        block_pop.popdown();
        if blocking {
            block_sender.emit(AppMsg::Unblock(block_name.clone()));
        } else {
            block_sender.emit(AppMsg::ConfirmBlockUser(block_name.clone()));
        }
    });
    list.append(&block);
    popover.set_child(Some(&list));
    more.set_popover(Some(&popover));
    more.connect_notify_local(Some("active"), {
        let menu_open = menu_open.clone();
        move |button, _| menu_open.set(button.is_active())
    });
    more
}

fn user_card_counts(user: &User, sender: Sender<AppMsg>) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    row.add_css_class("dn-user-card-counts");
    let username = user.username.clone();
    let commits = user.commits_count.unwrap_or(0);
    let following = user.following_count.unwrap_or(0);
    let followers = user.followers_count.unwrap_or(0);
    row.append(&profile_stat(
        commits,
        if commits == 1 { "commit" } else { "commits" },
        Some({
            let username = username.clone();
            move || AppMsg::OpenProfile(username.clone())
        }),
        sender.clone(),
    ));
    row.append(&profile_stat(
        following,
        "following",
        Some({
            let handle = username.clone();
            move || AppMsg::OpenConnections {
                handle: handle.clone(),
                kind: ConnectionsKind::Following,
            }
        }),
        sender.clone(),
    ));
    row.append(&profile_stat(
        followers,
        if followers == 1 {
            "follower"
        } else {
            "followers"
        },
        Some({
            let handle = username.clone();
            move || AppMsg::OpenConnections {
                handle: handle.clone(),
                kind: ConnectionsKind::Followers,
            }
        }),
        sender,
    ));
    row
}

fn user_card_live(user: &User, url: &str, sender: Sender<AppMsg>) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-user-card-live");
    pointer(&btn);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    inner.set_valign(gtk::Align::Center);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 0);
    copy.set_hexpand(true);
    let title = gtk::Label::new(Some(&format!("{} is live", user.display_name())));
    title.add_css_class("dn-name");
    title.set_xalign(0.0);
    title.set_ellipsize(pango::EllipsizeMode::End);
    copy.append(&title);
    let host = gtk::Label::new(Some(&hostname(url)));
    host.add_css_class("dn-muted");
    host.add_css_class("dn-mono");
    host.set_xalign(0.0);
    host.set_ellipsize(pango::EllipsizeMode::End);
    copy.append(&host);
    inner.append(&copy);
    let watch = gtk::Label::new(Some("Watch"));
    watch.add_css_class("dn-user-card-watch");
    inner.append(&watch);
    btn.set_child(Some(&inner));
    let url = url.to_owned();
    btn.connect_clicked(move |_| sender.emit(AppMsg::OpenWeb(url.clone())));
    btn
}

fn tag_feed_hover(
    row: &gtk::ListBoxRow,
    commit: &Commit,
    ctx: &FeedCtx,
    thread_root: Option<&str>,
) {
    let thread_id = thread_root.unwrap_or(commit.id.as_str());
    row.add_css_class(&format!("dn-thread-{thread_id}"));
    if let Some(author) = commit.author.as_ref() {
        row.add_css_class(&format!("dn-author-{}", author.id));
    }
    if let Some(at) = commit.created_at {
        let iso = at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for n in [10usize, 13] {
            if iso.len() >= n {
                row.add_css_class(&period_class(&iso[..n]));
            }
        }
    }
    bind_row_pointed(row);
    let Some(enabled) = ctx.hover.as_ref() else {
        return;
    };
    if !commit.is_deleted() {
        bind_commit_hover(row, thread_id.to_owned(), enabled.clone());
    }
}

fn period_class(period: &str) -> String {
    format!("dn-on-{}", period.replace([':', '+', '.'], "-"))
}

fn activity_period(date: &str, scale: &str) -> String {
    if scale == "day" {
        date.chars().take(13).collect()
    } else {
        date.to_owned()
    }
}

fn set_activity_period(list: &gtk::ListBox, period: Option<&str>) {
    let state = feed_hover(list);
    state.borrow_mut().period = period.map(str::to_owned);
    apply_feed_hover(list, &state.borrow());
}

fn scroll_to_period(list: &gtk::ListBox, period: &str) -> bool {
    let class = period_class(period);
    let mut child = list.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        let Ok(row) = widget.downcast::<gtk::ListBoxRow>() else {
            continue;
        };
        if row.has_css_class(&class) {
            row.grab_focus();
            return true;
        }
    }
    false
}

fn bind_row_pointed(row: &gtk::ListBoxRow) {
    let motion = gtk::EventControllerMotion::new();
    {
        let row = row.clone();
        motion.connect_enter(move |controller, _, _| {
            if !is_mouse_hover(controller) {
                return;
            }
            row.add_css_class("dn-pointed");
        });
    }
    {
        let row = row.clone();
        motion.connect_leave(move |_| {
            row.remove_css_class("dn-pointed");
        });
    }
    row.add_controller(motion);
}

fn resources_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources"))
}

pub fn register_icons() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    gtk::IconTheme::for_display(&display).add_search_path(resources_dir().join("icons"));
}

#[cfg(target_os = "macos")]
pub fn app_icon_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        resources_dir()
            .join("icons/hicolor/scalable/apps/sh.devnull.Client.svg")
            .to_string_lossy()
            .into_owned()
    })
}

pub fn refresh_mark_images(root: &gtk::Widget) {
    let path = mark_path(adw_is_dark());
    fn walk(widget: &gtk::Widget, path: &str) {
        if let Ok(image) = widget.clone().downcast::<gtk::Image>() {
            if image.has_css_class("dn-mark") {
                image.set_from_file(Some(path));
            }
        }
        let mut child = widget.first_child();
        while let Some(node) = child {
            walk(&node, path);
            child = node.next_sibling();
        }
    }
    if let Some(window) = root.root() {
        walk(window.upcast_ref(), path);
    } else {
        walk(root, path);
    }
}

pub fn santa_hat_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        resources_dir()
            .join("icons/hicolor/scalable/status/santa-hat.svg")
            .to_string_lossy()
            .into_owned()
    })
    .as_str()
}

pub fn mark_path(dark: bool) -> &'static str {
    if dark {
        static DARK: OnceLock<String> = OnceLock::new();
        DARK.get_or_init(|| {
            resources_dir()
                .join("icons/hicolor/scalable/apps/devnull-mark-dark.svg")
                .to_string_lossy()
                .into_owned()
        })
    } else {
        static LIGHT: OnceLock<String> = OnceLock::new();
        LIGHT.get_or_init(|| {
            resources_dir()
                .join("icons/hicolor/scalable/apps/devnull-mark.svg")
                .to_string_lossy()
                .into_owned()
        })
    }
}

pub fn wordmark_markup() -> String {
    let color = if adw_is_dark() { "#ff8a4c" } else { "#d9480f" };
    format!("/dev<span foreground=\"{color}\">/</span>null")
}

pub fn logo_menu(sender: Sender<AppMsg>) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(true);
    popover.set_position(gtk::PositionType::Bottom);
    popover.add_css_class("dn-logo-menu");
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let home = devnull_api::default_base_url();
    list.append(&logo_menu_item(
        "Open in browser",
        {
            let sender = sender.clone();
            let home = home.clone();
            move || sender.emit(AppMsg::OpenWeb(home.clone()))
        },
        &popover,
    ));
    list.append(&logo_menu_item(
        "Copy link",
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::CopyHomeLink)
        },
        &popover,
    ));
    list.append(&logo_menu_item(
        "Source code",
        {
            let sender = sender.clone();
            move || {
                sender.emit(AppMsg::OpenWeb(
                    "https://github.com/dev-null-sh/dev-null.sh".into(),
                ))
            }
        },
        &popover,
    ));
    popover.set_child(Some(&list));
    popover
}

fn logo_menu_item(
    label: &str,
    on_click: impl Fn() + 'static,
    popover: &gtk::Popover,
) -> gtk::Button {
    let btn = gtk::Button::with_label(label);
    btn.add_css_class("flat");
    btn.add_css_class("dn-nav-btn");
    pointer(&btn);
    let popover = popover.clone();
    btn.connect_clicked(move |_| {
        popover.popdown();
        on_click();
    });
    btn
}

pub struct UserMenu {
    pub popover: gtk::Popover,
    avatar: gtk::Box,
    name: gtk::Label,
    handle: gtk::Label,
}

impl UserMenu {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        Self::build(sender, gtk::PositionType::Top)
    }

    pub fn for_header(sender: Sender<AppMsg>) -> Self {
        Self::build(sender, gtk::PositionType::Bottom)
    }

    fn build(sender: Sender<AppMsg>, position: gtk::PositionType) -> Self {
        let popover = gtk::Popover::new();
        popover.set_has_arrow(true);
        popover.set_position(position);
        popover.add_css_class("dn-user-popover");
        popover.set_size_request(240, -1);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let avatar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        avatar.add_css_class("dn-nav-avatar");
        avatar.set_valign(gtk::Align::Center);
        header.append(&avatar);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        who.set_hexpand(true);
        let name = gtk::Label::new(None);
        name.add_css_class("dn-name");
        name.set_xalign(0.0);
        name.set_ellipsize(pango::EllipsizeMode::End);
        who.append(&name);
        let handle = gtk::Label::new(None);
        handle.add_css_class("dn-handle");
        handle.set_xalign(0.0);
        handle.set_ellipsize(pango::EllipsizeMode::End);
        who.append(&handle);
        header.append(&who);
        let header_btn = gtk::Button::new();
        header_btn.add_css_class("flat");
        header_btn.add_css_class("dn-user-menu-header");
        header_btn.set_tooltip_text(Some("Your profile"));
        header_btn.set_child(Some(&header));
        pointer(&header_btn);
        let header_popover = popover.clone();
        let header_sender = sender.clone();
        header_btn.connect_clicked(move |_| {
            header_popover.popdown();
            header_sender.emit(AppMsg::OpenMe);
        });
        list.append(&header_btn);
        list.append(&menu_separator());

        let home = devnull_api::default_base_url();
        list.append(&user_menu_item(
            "dn-star-symbolic",
            "Starred",
            {
                let sender = sender.clone();
                move || sender.emit(AppMsg::Select(Nav::Starred))
            },
            &popover,
        ));
        list.append(&user_menu_item(
            "dn-user-round-symbolic",
            "Profile",
            {
                let sender = sender.clone();
                move || sender.emit(AppMsg::OpenMe)
            },
            &popover,
        ));
        list.append(&user_menu_item(
            "dn-settings-2-symbolic",
            "Settings",
            {
                let sender = sender.clone();
                move || sender.emit(AppMsg::OpenSettings)
            },
            &popover,
        ));
        list.append(&menu_separator());
        list.append(&user_menu_item(
            "dn-book-open-symbolic",
            "About",
            {
                let sender = sender.clone();
                let home = home.clone();
                move || sender.emit(AppMsg::OpenWeb(format!("{home}/about")))
            },
            &popover,
        ));
        list.append(&user_menu_item(
            "dn-layout-grid-symbolic",
            "Apps",
            {
                let sender = sender.clone();
                let home = home.clone();
                move || sender.emit(AppMsg::OpenWeb(format!("{home}/apps")))
            },
            &popover,
        ));
        list.append(&user_menu_item(
            "dn-file-text-symbolic",
            "Terms",
            {
                let sender = sender.clone();
                let home = home.clone();
                move || sender.emit(AppMsg::OpenWeb(format!("{home}/terms")))
            },
            &popover,
        ));
        list.append(&user_menu_item(
            "dn-shield-symbolic",
            "Privacy",
            {
                let sender = sender.clone();
                let home = home.clone();
                move || sender.emit(AppMsg::OpenWeb(format!("{home}/privacy")))
            },
            &popover,
        ));
        list.append(&user_menu_item(
            "dn-github-symbolic",
            "GitHub",
            {
                let sender = sender.clone();
                move || {
                    sender.emit(AppMsg::OpenWeb(
                        "https://github.com/dev-null-sh/dev-null.sh".into(),
                    ))
                }
            },
            &popover,
        ));
        list.append(&menu_separator());
        list.append(&user_menu_item(
            "dn-log-out-symbolic",
            "Log out",
            {
                let sender = sender.clone();
                move || sender.emit(AppMsg::SignOut)
            },
            &popover,
        ));
        popover.set_child(Some(&list));
        Self {
            popover,
            avatar,
            name,
            handle,
        }
    }

    pub fn set_user(&self, user: Option<&User>) {
        fill_avatar(&self.avatar, user, 36, false);
        self.name
            .set_label(user.map(User::display_name).unwrap_or_default());
        self.handle.set_label(
            &user
                .map(|user| format!("@{}", user.username))
                .unwrap_or_default(),
        );
    }
}

fn menu_separator() -> gtk::Separator {
    let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    sep.add_css_class("dn-menu-sep");
    sep
}

fn user_menu_item(
    icon: &str,
    label: &str,
    on_click: impl Fn() + 'static,
    popover: &gtk::Popover,
) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-nav-btn");
    pointer(&btn);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.append(&named_icon(icon, 16));
    let text = gtk::Label::new(Some(label));
    text.set_xalign(0.0);
    text.set_hexpand(true);
    row.append(&text);
    btn.set_child(Some(&row));
    let popover = popover.clone();
    btn.connect_clicked(move |_| {
        popover.popdown();
        on_click();
    });
    btn
}

pub fn pastel_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        resources_dir()
            .join("icons/hicolor/scalable/status/pastel-de-nata.svg")
            .to_string_lossy()
            .into_owned()
    })
    .as_str()
}

fn named_icon(name: &str, pixel_size: i32) -> gtk::Image {
    let image = gtk::Image::from_icon_name(name);
    image.set_pixel_size(pixel_size);
    image
}

fn pastel_icon(pixel_size: i32) -> gtk::Image {
    let image = gtk::Image::from_file(pastel_path());
    image.set_pixel_size(pixel_size);
    image
}

pub fn bind_window_scroll(
    bar: &gtk::Scrollbar,
    stack: &gtk::Stack,
    sidebar: &impl IsA<gtk::Widget>,
    nav_scroll: &gtk::ScrolledWindow,
    aside: &impl IsA<gtk::Widget>,
    pages: &[(&str, gtk::ScrolledWindow)],
) {
    for (_, scroll) in pages {
        scroll.set_vscrollbar_policy(gtk::PolicyType::External);
        scroll.set_overlay_scrolling(false);
    }
    bar.set_orientation(gtk::Orientation::Vertical);
    bar.set_halign(gtk::Align::End);
    bar.set_valign(gtk::Align::Fill);
    bar.set_hexpand(false);
    bar.set_vexpand(true);
    bar.set_can_focus(false);
    bar.add_css_class("dn-window-scroll");

    let pages: Rc<Vec<(String, gtk::ScrolledWindow)>> = Rc::new(
        pages
            .iter()
            .map(|(name, scroll)| ((*name).to_string(), scroll.clone()))
            .collect(),
    );
    let current = Rc::new(RefCell::new(None::<gtk::Adjustment>));
    let sync = {
        let bar = bar.clone();
        let stack = stack.clone();
        let pages = pages.clone();
        let current = current.clone();
        Rc::new(move || {
            let name = stack.visible_child_name();
            let scroll = name.as_deref().and_then(|name| {
                pages
                    .iter()
                    .find(|(page, _)| page == name)
                    .map(|(_, scroll)| scroll)
            });
            match scroll {
                Some(scroll) => {
                    let adj = scroll.vadjustment();
                    bar.set_adjustment(Some(&adj));
                    let overflow = adj.upper() - adj.lower() > adj.page_size() + 1.0;
                    bar.set_visible(overflow);
                    current.replace(Some(adj));
                }
                None => {
                    bar.set_visible(false);
                    current.replace(None);
                }
            }
        })
    };
    for (_, scroll) in pages.iter() {
        scroll.vadjustment().connect_changed({
            let sync = sync.clone();
            move |_| sync()
        });
        scroll
            .vadjustment()
            .connect_notify_local(Some("page-size"), {
                let sync = sync.clone();
                move |_, _| sync()
            });
    }
    stack.connect_notify_local(Some("visible-child-name"), {
        let sync = sync.clone();
        move |_, _| sync()
    });
    sync();

    // Wheel over the sidebar scrolls only the nav list — never the main feed.
    {
        let controller = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::KINETIC,
        );
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let nav_adj = nav_scroll.vadjustment();
        controller.connect_scroll(move |controller, _, dy| {
            let delta = if controller.unit() == gtk::gdk::ScrollUnit::Wheel {
                dy * nav_adj.step_increment().max(48.0)
            } else {
                dy
            };
            let upper = (nav_adj.upper() - nav_adj.page_size()).max(nav_adj.lower());
            if nav_adj.upper() - nav_adj.lower() > nav_adj.page_size() + 1.0 {
                nav_adj.set_value((nav_adj.value() + delta).clamp(nav_adj.lower(), upper));
            }
            glib::Propagation::Stop
        });
        sidebar
            .upcast_ref::<gtk::Widget>()
            .add_controller(controller);
    }

    {
        let controller = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::KINETIC,
        );
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let current = current.clone();
        controller.connect_scroll(move |controller, _, dy| {
            let Some(adj) = current.borrow().clone() else {
                return glib::Propagation::Proceed;
            };
            let delta = if controller.unit() == gtk::gdk::ScrollUnit::Wheel {
                dy * adj.step_increment().max(48.0)
            } else {
                dy
            };
            let upper = (adj.upper() - adj.page_size()).max(adj.lower());
            adj.set_value((adj.value() + delta).clamp(adj.lower(), upper));
            glib::Propagation::Stop
        });
        aside.upcast_ref::<gtk::Widget>().add_controller(controller);
    }
}

pub fn apply_pointer_cursors(widget: &impl IsA<gtk::Widget>) {
    walk_pointer(widget.upcast_ref());
    crate::macos::track_cursors(widget);
}

fn walk_pointer(widget: &gtk::Widget) {
    if widget.is::<gtk::Button>()
        || widget.is::<gtk::CheckButton>()
        || widget.is::<gtk::MenuButton>()
        || widget.is::<gtk::Switch>()
        || widget.is::<gtk::DropDown>()
    {
        pointer(widget);
    } else if widget.is::<gtk::TextView>()
        || widget.is::<gtk::Entry>()
        || widget.is::<gtk::SearchEntry>()
        || widget.is::<gtk::PasswordEntry>()
    {
        widget.set_cursor_from_name(Some("text"));
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        walk_pointer(&node);
        child = node.next_sibling();
    }
}

pub fn relative_time(dt: Option<DateTime<Utc>>) -> String {
    let Some(dt) = dt else {
        return String::new();
    };
    let delta = Utc::now() - dt;
    let secs = delta.num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn timezone_city(zone: &str) -> String {
    zone.rsplit('/').next().unwrap_or(zone).replace('_', " ")
}

pub(crate) fn pastel_reset_clock(timezone: Option<&str>) -> String {
    let next = (Utc::now().date_naive() + ChronoDuration::days(1))
        .and_hms_opt(0, 0, 0)
        .map(|naive| Utc.from_utc_datetime(&naive))
        .unwrap_or_else(Utc::now);
    let local = next.with_timezone(&Local);
    let hour = local.hour();
    let minute = local.minute();
    let (hour12, ampm) = if hour == 0 {
        (12, "AM")
    } else if hour < 12 {
        (hour, "AM")
    } else if hour == 12 {
        (12, "PM")
    } else {
        (hour - 12, "PM")
    };
    let city = timezone
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
        .map(timezone_city)
        .or_else(|| local_timezone().as_deref().map(timezone_city))
        .unwrap_or_else(|| "local time".into());
    format!("{hour12}:{minute:02} {ampm} {city}")
}

fn pastel_award_tooltip(count: i64, remaining: Option<i64>, timezone: Option<&str>) -> String {
    let given = if count == 1 {
        "1 pastel".into()
    } else {
        format!("{count} pastéis")
    };
    let reset = pastel_reset_clock(timezone);
    match remaining {
        Some(left) => format!("Give a pastel · {left} left today · resets at {reset}"),
        None => format!("{given} · resets at {reset}"),
    }
}

pub fn clock_time(dt: Option<DateTime<Utc>>) -> String {
    let Some(dt) = dt else {
        return String::new();
    };
    let local = dt.with_timezone(&Local);
    let hour = local.hour();
    let minute = local.minute();
    let (hour12, ampm) = if hour == 0 {
        (12, "AM")
    } else if hour < 12 {
        (hour, "AM")
    } else if hour == 12 {
        (12, "PM")
    } else {
        (hour - 12, "PM")
    };
    format!("{hour12}:{minute:02} {ampm}")
}

fn absolute_local_time(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&Local)
        .format("%a, %d %b %Y %H:%M:%S %Z")
        .to_string()
}

/// Relative stamp that reveals absolute times on tap (web #1549) as well as hover.
fn commit_time_label(commit: &Commit) -> gtk::Widget {
    let relative = relative_time(commit.created_at);
    let time = gtk::Label::new(Some(&relative));
    time.add_css_class("dn-mono");
    time.add_css_class("dn-muted");
    let Some(at) = commit.created_at else {
        return time.upcast();
    };
    let yours = absolute_local_time(at);
    let mut tip = yours.clone();
    if let Some(zone) = commit
        .author
        .as_ref()
        .and_then(|author| author.timezone.as_deref())
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
    {
        tip = format!("{yours}\nAuthor timezone: {zone}");
    }
    time.set_tooltip_text(Some(&tip));
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-time-btn");
    btn.set_child(Some(&time));
    pointer(&btn);
    let popover = gtk::Popover::new();
    popover.set_autohide(true);
    popover.set_has_arrow(true);
    popover.set_position(gtk::PositionType::Bottom);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(10);
    body.set_margin_end(10);
    let yours_label = gtk::Label::new(Some(&format!("Your time\n{yours}")));
    yours_label.set_xalign(0.0);
    yours_label.add_css_class("dn-mono");
    body.append(&yours_label);
    if let Some(zone) = commit
        .author
        .as_ref()
        .and_then(|author| author.timezone.as_deref())
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
    {
        let theirs = gtk::Label::new(Some(&format!("Author timezone\n{zone}")));
        theirs.set_xalign(0.0);
        theirs.add_css_class("dn-mono");
        theirs.add_css_class("dn-muted");
        body.append(&theirs);
    }
    popover.set_child(Some(&body));
    popover.set_parent(&btn);
    btn.connect_clicked(move |_| {
        popover.popup();
    });
    btn.upcast()
}

pub fn lane_color(user: Option<&User>, dark: bool) -> String {
    user.and_then(|u| u.lane.as_ref())
        .map(|l| l.css_color(dark))
        .unwrap_or_else(|| Lane::Palette(0).css_color(dark))
}

fn lane_named_label(user: Option<&User>, name: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(name));
    label.add_css_class("dn-name");
    label.set_xalign(0.0);
    label.set_ellipsize(pango::EllipsizeMode::End);
    if user.is_some() {
        label.add_css_class("dn-lane-name");
        label.add_css_class(&hex_tone_class(&lane_color(user, adw_is_dark())));
    }
    label
}

pub fn lane_class(user: Option<&User>) -> &'static str {
    match user.and_then(|u| u.lane.as_ref()) {
        Some(Lane::Palette(i)) => match *i % 6 {
            0 => "lane-0",
            1 => "lane-1",
            2 => "lane-2",
            3 => "lane-3",
            4 => "lane-4",
            _ => "lane-5",
        },
        _ => "lane-0",
    }
}

fn css_hex_token(hex: &str) -> String {
    let digits = hex.trim().trim_start_matches('#');
    if matches!(digits.len(), 3 | 4 | 6 | 8) && digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("#{digits}")
    } else {
        Lane::Palette(0).css_color(adw_is_dark())
    }
}

fn hex_tone_css(color: &str, class: &str) -> String {
    format!(
        ".dn-ring.{class} {{ box-shadow: 0 0 0 2px {color}; }}\n\
         .dn-achievements-chip.{class} {{ color: {color}; border: 1px solid alpha({color}, 0.25); background-color: alpha({color}, 0.08); }}\n\
         .dn-badge.unlocked.{class}:hover,\n\
         .dn-badge.unlocked.{class}.hover,\n\
         button.dn-badge-chip:hover .dn-badge.unlocked.{class} {{ border-color: {color}; }}\n\
         .dn-name.dn-lane-name.{class} {{ color: {color}; }}\n\
         .dn-notif-node.{class} {{ border-color: {color}; }}\n\
         .dn-notif-icon.{class} {{ color: {color}; }}\n\
         .dn-guild-lane-ring.{class} {{ border-color: {color}; }}\n"
    )
}

/// A CSS class for the resolved lane hex, including custom colors the palette classes miss.
fn hex_tone_class(hex: &str) -> String {
    let color = css_hex_token(hex);
    let class = format!(
        "dn-hex-{}",
        color.trim_start_matches('#').to_ascii_lowercase()
    );
    thread_local! {
        static PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
        static SEEN: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
        static SHEET: RefCell<String> = const { RefCell::new(String::new()) };
    }
    SEEN.with(|seen| {
        let mut seen = seen.borrow_mut();
        if !seen.insert(class.clone()) {
            return;
        }
        SHEET.with(|sheet| {
            let mut sheet = sheet.borrow_mut();
            sheet.push_str(&hex_tone_css(&color, &class));
            PROVIDER.with(|slot| {
                let mut slot = slot.borrow_mut();
                let provider = slot.get_or_insert_with(|| {
                    let provider = gtk::CssProvider::new();
                    if let Some(display) = gtk::gdk::Display::default() {
                        gtk::style_context_add_provider_for_display(
                            &display,
                            &provider,
                            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                        );
                    }
                    provider
                });
                provider.load_from_string(&sheet);
            });
        });
    });
    class
}

pub fn copy_text(text: &str) -> bool {
    let Some(display) = gtk::gdk::Display::default() else {
        return false;
    };
    display.clipboard().set_text(text);
    true
}

pub fn short_hash(commit: &Commit) -> String {
    if let Some(hash) = commit.short_hash.as_deref().filter(|s| !s.is_empty()) {
        return hash.to_owned();
    }
    let compact: String = commit.id.chars().filter(|c| *c != '-').collect();
    if compact.len() <= 7 {
        compact
    } else {
        compact[compact.len() - 7..].to_owned()
    }
}

pub fn commit_url(commit: &Commit) -> String {
    if let Some(url) = commit.html_url.as_deref().filter(|s| !s.is_empty()) {
        return url.to_owned();
    }
    let base = devnull_api::default_base_url()
        .trim_end_matches('/')
        .to_owned();
    match commit.author.as_ref() {
        Some(user) => format!("{base}/@{}/commits/{}", user.username, commit.id),
        None => format!("{base}/commits/{}", commit.id),
    }
}

pub fn commit_id_from_row(row: &gtk::ListBoxRow) -> Option<String> {
    row.widget_name()
        .strip_prefix("commit-")
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

pub fn focused_commit_id(list: &gtk::ListBox) -> Option<String> {
    focused_commit_row(list).and_then(|row| commit_id_from_row(&row))
}

/// Bring a commit row to the top of its scroller, leaving a sliver of the parent above it.
pub fn scroll_commit_into_view(list: &gtk::ListBox, id: &str) {
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        if commit_id_from_row(&row).as_deref() == Some(id) {
            let Some(scroll) = row
                .ancestor(gtk::ScrolledWindow::static_type())
                .and_then(|widget| widget.downcast::<gtk::ScrolledWindow>().ok())
            else {
                return;
            };
            let Some(bounds) = row.compute_bounds(&scroll) else {
                return;
            };
            let adj = scroll.vadjustment();
            let y = f64::from(bounds.y()) + adj.value();
            adj.set_value((y - 24.0).max(adj.lower()));
            return;
        }
        index += 1;
    }
}

pub fn paint_focused_star(list: &gtk::ListBox, starred: bool, count: i64) {
    let Some(row) = focused_commit_row(list) else {
        return;
    };
    let Some(star) = find_css_class(row.upcast_ref(), "dn-star")
        .and_then(|widget| widget.downcast::<gtk::Button>().ok())
    else {
        return;
    };
    paint_star(&star, starred, count);
}

fn focused_commit_row(list: &gtk::ListBox) -> Option<gtk::ListBoxRow> {
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        if row.has_css_class("dn-commit") && holds_focus(&row) {
            return Some(row);
        }
        index += 1;
    }
    None
}

fn find_css_class(widget: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
    if widget.has_css_class(class) {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        if let Some(found) = find_css_class(&node, class) {
            return Some(found);
        }
        child = node.next_sibling();
    }
    None
}

pub fn move_commit_focus(list: &gtk::ListBox, step: i32) {
    let mut rows = Vec::new();
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        if row.has_css_class("dn-commit") {
            rows.push(row);
        }
        index += 1;
    }
    if rows.is_empty() {
        return;
    }
    let current = rows.iter().position(holds_focus);
    let next = match current {
        None if step > 0 => 0,
        None => rows.len() - 1,
        Some(at) => at.saturating_add_signed(step as isize).min(rows.len() - 1),
    };
    let row = &rows[next];
    row.grab_focus();
    scroll_row_into_view(row);
}

fn holds_focus(widget: &impl IsA<gtk::Widget>) -> bool {
    let widget = widget.upcast_ref::<gtk::Widget>();
    let Some(root) = widget.root() else {
        return false;
    };
    let Some(focus) = root.focus() else {
        return false;
    };
    &focus == widget || focus.is_ancestor(widget)
}

fn scroll_row_into_view(row: &gtk::ListBoxRow) {
    let Some(scroll) = row
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_then(|widget| widget.downcast::<gtk::ScrolledWindow>().ok())
    else {
        return;
    };
    let Some(bounds) = row.compute_bounds(&scroll) else {
        return;
    };
    let adj = scroll.vadjustment();
    let y = f64::from(bounds.y());
    let height = f64::from(bounds.height());
    let value = adj.value();
    let page = adj.page_size();
    if y < 0.0 {
        adj.set_value(value + y);
    } else if y + height > page {
        adj.set_value(value + y + height - page);
    }
}

pub fn day_key(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&Local).date_naive().to_string()
}

pub fn day_label(dt: DateTime<Utc>) -> String {
    let local = dt.with_timezone(&Local);
    let today = Local::now().date_naive();
    let day = local.date_naive();
    if day == today {
        "Today".into()
    } else if today.pred_opt() == Some(day) {
        "Yesterday".into()
    } else {
        local.format("%a, %b %e").to_string()
    }
}

fn rgb(hex: &str) -> (f64, f64, f64) {
    let h = hex.trim_start_matches('#');
    if h.len() < 6 {
        return (0.23, 0.44, 0.88);
    }
    let parse = |i| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(0) as f64 / 255.0;
    (parse(0), parse(2), parse(4))
}

fn rail_gray(dark: bool) -> (f64, f64, f64) {
    if dark {
        (0.21, 0.21, 0.23)
    } else {
        (0.83, 0.84, 0.87)
    }
}

fn surface(dark: bool) -> (f64, f64, f64) {
    if dark {
        (0.09, 0.09, 0.10)
    } else {
        (1.0, 1.0, 1.0)
    }
}

const RAIL_WIDTH: i32 = 64;
const RAIL_AVATAR: i32 = 40;
const RAIL_NODE_Y: f64 = 32.0;
/// Compact reply avatar (web `sm:size-7`).
const REPLY_AVATAR: i32 = 28;
const REPLY_AVATAR_RING: i32 = 8;
/// Nested indent (web `sm:[--indent:38px]`).
const REPLY_INDENT: i32 = 38;
/// Elbow lands on the reply avatar center (web `sm:h-6`).
const REPLY_NODE_Y: f64 = 24.0;
/// Incoming sibling stub (web `h-1.5`).
const REPLY_LINK_TOP: f64 = 6.0;
/// Outgoing sibling line resumes below the avatar (web `sm:top-[42px]`).
const REPLY_LINK_RESUME: f64 = 42.0;
/// Tailwind `rounded-bl-xl`.
const REPLY_ELBOW_RADIUS: f64 = 12.0;
/// Web elbow width is `indent - spine - 3px`.
const REPLY_ELBOW_GAP: f64 = 3.0;
const MAX_THREAD_DEPTH: u8 = 3;
const REPLY_DASH: [f64; 2] = [3.0, 3.0];
/// Newest first-level replies shown under a post before "N replies" is opened.
pub const PREVIEW_REPLIES: usize = 3;

pub fn sort_replies_newest_first(replies: &mut [Commit]) {
    replies.sort_by(|a, b| reply_recency(b).cmp(&reply_recency(a)));
}

fn reply_recency(commit: &Commit) -> (Option<DateTime<Utc>>, &str) {
    (commit.created_at, commit.id.as_str())
}

/// `replies` is newest-first. Collapsed posts show the newest (last) N; nested
/// replies stay hidden until that parent is opened.
pub fn visible_replies(replies: &[Commit], expanded: bool, depth: u8) -> &[Commit] {
    if expanded {
        replies
    } else if depth == 0 {
        &replies[..replies.len().min(PREVIEW_REPLIES)]
    } else {
        &[]
    }
}

pub fn staged_avatar_top() -> i32 {
    RAIL_NODE_Y as i32 - RAIL_AVATAR / 2
}
const RAIL_AVATAR_TOP: i32 = 10;
/// Centre of the end dot on the actions row (web #1544: 14px up on a 28px row).
const RAIL_TERMINATOR_PAD: f64 = 14.0;
const RAIL_DOT_RING: f64 = 7.0;
const RAIL_DOT_FILL: f64 = 4.0;
/// Clearance under a live avatar so the rail does not run through the LIVE badge.
const LIVE_BADGE_CLEARANCE: f64 = 10.0;

fn reply_split_y(height: f64) -> f64 {
    (height - RAIL_DOT_RING - 4.0).max(RAIL_NODE_Y + RAIL_DOT_RING * 2.0)
}
const STAGED_RING: f64 = 22.0;

fn reply_indent(depth: u8) -> i32 {
    i32::from(depth.saturating_sub(1).min(MAX_THREAD_DEPTH - 1)) * REPLY_INDENT
}

fn reply_rail_width(depth: u8) -> i32 {
    RAIL_WIDTH + reply_indent(depth)
}

fn reply_chrome_width(depth: u8) -> i32 {
    reply_rail_width(depth) + REPLY_AVATAR + REPLY_AVATAR_RING
}

fn reply_spine_x(depth: u8) -> f64 {
    if depth <= 1 {
        f64::from(RAIL_WIDTH) / 2.0
    } else {
        f64::from(RAIL_WIDTH + reply_indent(depth - 1)) + f64::from(REPLY_AVATAR) / 2.0
    }
}

fn reply_avatar_left(depth: u8) -> f64 {
    f64::from(RAIL_WIDTH + reply_indent(depth))
}

fn reply_content_offset(depth: u8) -> i32 {
    if depth == 0 {
        RAIL_WIDTH
    } else {
        reply_chrome_width(depth) + 10
    }
}

pub fn rail(color: &str, previous: Option<&str>, variant: RailKind) -> gtk::DrawingArea {
    rail_area(color, previous, variant, false, false)
}

fn rail_area(
    color: &str,
    previous: Option<&str>,
    variant: RailKind,
    skip_node: bool,
    live: bool,
) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    let nested_depth = match variant {
        RailKind::Nested { depth, .. } => Some(depth),
        _ => None,
    };
    let rail_width = nested_depth.map_or(RAIL_WIDTH, reply_chrome_width);
    area.set_content_width(rail_width);
    area.set_size_request(rail_width, -1);
    area.set_content_height(match variant {
        RailKind::Commit {
            terminator: true,
            reply_tail: false,
            ..
        } => 96,
        RailKind::Nested { .. }
        | RailKind::Commit {
            reply_tail: true, ..
        } => 0,
        RailKind::Day | RailKind::Segment | RailKind::Dashed => 1,
        _ => 64,
    });
    area.set_hexpand(false);
    area.set_vexpand(true);
    area.add_css_class("dn-rail");
    if nested_depth.is_some() {
        area.add_css_class("dn-rail-nested");
        area.set_overflow(gtk::Overflow::Visible);
    }
    let dark = adw_is_dark();
    let has_previous = previous.is_some();
    let (cr, cg, cb) = rgb(color);
    let (pr, pg, pb) = previous.map(rgb).unwrap_or_else(|| rail_gray(dark));
    let (sr, sg, sb) = surface(dark);
    let (gr, gg, gb) = rail_gray(dark);
    area.set_draw_func(move |_, cairo, _width, height| {
        let cx = f64::from(RAIL_WIDTH) / 2.0;
        let h = f64::from(height);
        let node_y = RAIL_NODE_Y;
        match variant {
            RailKind::Day => {}
            RailKind::Segment | RailKind::Dashed => {
                cairo.set_line_width(2.0);
                if matches!(variant, RailKind::Dashed) {
                    cairo.set_dash(&[4.0, 4.0], 0.0);
                    cairo.set_source_rgb(gr, gg, gb);
                } else {
                    cairo.set_source_rgb(cr, cg, cb);
                }
                cairo.move_to(cx, 0.0);
                cairo.line_to(cx, h);
                cairo.stroke().ok();
                cairo.set_dash(&[], 0.0);
            }
            RailKind::Nested {
                first,
                continues,
                spine,
                depth,
                parent,
            } => {
                draw_reply_links(
                    cairo,
                    depth,
                    first,
                    continues,
                    spine,
                    h,
                    parent.unwrap_or((pr, pg, pb)),
                    (pr, pg, pb),
                    (cr, cg, cb),
                );
            }
            RailKind::Root => {
                if has_previous {
                    cairo.set_line_width(2.0);
                    cairo.set_source_rgb(gr, gg, gb);
                    cairo.move_to(cx, 0.0);
                    cairo.line_to(cx, node_y);
                    cairo.stroke().ok();
                }
                if !skip_node {
                    draw_rail_dot(
                        cairo,
                        (cx, node_y),
                        (gr, gg, gb),
                        (sr, sg, sb),
                        DotStyle::Hollow,
                    );
                }
            }
            RailKind::Commit {
                incoming,
                terminator,
                dashed_in,
                reply_tail,
            } => {
                cairo.set_line_width(2.0);
                if incoming {
                    if dashed_in {
                        cairo.set_dash(&[4.0, 4.0], 0.0);
                        cairo.set_source_rgb(gr, gg, gb);
                    } else {
                        cairo.set_source_rgb(pr, pg, pb);
                    }
                    cairo.move_to(cx, 0.0);
                    cairo.line_to(cx, node_y);
                    cairo.stroke().ok();
                    cairo.set_dash(&[], 0.0);
                }
                cairo.set_source_rgb(cr, cg, cb);
                if reply_tail {
                    let split_y = reply_split_y(h);
                    let tail_start = if live {
                        f64::from(RAIL_AVATAR_TOP + RAIL_AVATAR) + LIVE_BADGE_CLEARANCE
                    } else {
                        node_y
                    };
                    cairo.move_to(cx, tail_start.min(split_y));
                    cairo.line_to(cx, split_y);
                    cairo.stroke().ok();
                    draw_rail_dot(
                        cairo,
                        (cx, split_y),
                        (cr, cg, cb),
                        (sr, sg, sb),
                        DotStyle::Filled,
                    );
                } else {
                    let tail_end = if terminator {
                        h - RAIL_TERMINATOR_PAD
                    } else {
                        h
                    };
                    let tail_start = if live {
                        f64::from(RAIL_AVATAR_TOP + RAIL_AVATAR) + LIVE_BADGE_CLEARANCE
                    } else {
                        node_y
                    };
                    cairo.move_to(cx, tail_start.min(tail_end));
                    cairo.line_to(cx, tail_end);
                    cairo.stroke().ok();
                    if terminator {
                        draw_rail_dot(
                            cairo,
                            (cx, tail_end),
                            (cr, cg, cb),
                            (sr, sg, sb),
                            DotStyle::Filled,
                        );
                    }
                }
                if !skip_node {
                    draw_rail_dot(
                        cairo,
                        (cx, node_y),
                        (cr, cg, cb),
                        (sr, sg, sb),
                        DotStyle::Filled,
                    );
                }
            }
        }
    });
    area
}

#[derive(Clone, Copy)]
enum DotStyle {
    Filled,
    Hollow,
}

fn draw_rail_dot(
    cairo: &gtk::cairo::Context,
    at: (f64, f64),
    lane: (f64, f64, f64),
    surface: (f64, f64, f64),
    style: DotStyle,
) {
    let (cx, cy) = at;
    let (ring, fill) = (RAIL_DOT_RING, RAIL_DOT_FILL);
    cairo.set_source_rgb(surface.0, surface.1, surface.2);
    cairo.arc(cx, cy, ring + 4.0, 0.0, std::f64::consts::TAU);
    cairo.fill().ok();
    cairo.set_line_width(2.0);
    cairo.set_source_rgb(lane.0, lane.1, lane.2);
    cairo.arc(cx, cy, ring, 0.0, std::f64::consts::TAU);
    cairo.stroke().ok();
    if !matches!(style, DotStyle::Hollow) {
        cairo.set_source_rgb(lane.0, lane.1, lane.2);
        cairo.arc(cx, cy, fill, 0.0, std::f64::consts::TAU);
        cairo.fill().ok();
    }
}

fn commit_rail(
    color: &str,
    previous: Option<&str>,
    variant: RailKind,
    author: Option<&User>,
    grouped: bool,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let skip_node = author.is_some() && !grouped && matches!(variant, RailKind::Commit { .. });
    let live = author.is_some_and(User::is_live);
    let area = rail_area(color, previous, variant, skip_node, live);
    if !skip_node {
        return area.upcast();
    }
    fill_rail_overlay(RAIL_WIDTH, area, &rail_avatar_node(author, sender), false).upcast()
}

fn fill_rail_overlay(
    width: i32,
    area: gtk::DrawingArea,
    node: &impl IsA<gtk::Widget>,
    nested: bool,
) -> gtk::Overlay {
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-rail");
    if nested {
        overlay.add_css_class("dn-rail-nested");
    }
    overlay.set_hexpand(false);
    overlay.set_vexpand(true);
    overlay.set_halign(gtk::Align::Start);
    overlay.set_valign(gtk::Align::Fill);
    overlay.set_overflow(gtk::Overflow::Visible);
    overlay.set_size_request(width, -1);
    let sizer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    sizer.set_size_request(width, 1);
    sizer.set_hexpand(false);
    sizer.set_vexpand(true);
    overlay.set_child(Some(&sizer));
    area.set_content_width(width);
    area.set_content_height(0);
    area.set_size_request(width, -1);
    area.set_halign(gtk::Align::Fill);
    area.set_valign(gtk::Align::Fill);
    area.set_hexpand(true);
    area.set_vexpand(true);
    overlay.add_overlay(&area);
    overlay.set_clip_overlay(&area, false);
    overlay.add_overlay(node);
    overlay.set_clip_overlay(node, false);
    overlay
}

fn nested_kind(chrome: CommitChrome, color: &str) -> RailKind {
    RailKind::Nested {
        first: chrome.first,
        continues: !chrome.last,
        spine: chrome.spine,
        depth: chrome.depth.min(MAX_THREAD_DEPTH),
        parent: Some(chrome.parent_rgb.unwrap_or_else(|| rgb(color))),
    }
}

fn append_reply_rail(
    outer: &gtk::Box,
    color: &str,
    previous_lane: Option<&str>,
    depth: u8,
    flattened: bool,
    chrome: CommitChrome,
    node: &impl IsA<gtk::Widget>,
) {
    if flattened {
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_size_request(reply_rail_width(depth), 1);
        outer.append(&spacer);
        outer.append(node);
        return;
    }
    node.set_halign(gtk::Align::Start);
    node.set_valign(gtk::Align::Start);
    node.set_margin_start(RAIL_WIDTH + reply_indent(depth));
    outer.append(&fill_rail_overlay(
        reply_chrome_width(depth),
        rail(color, previous_lane, nested_kind(chrome, color)),
        node,
        true,
    ));
}

fn reply_avatar_node(user: Option<&User>, sender: Sender<AppMsg>) -> gtk::Widget {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-rail-avatar");
    btn.set_overflow(gtk::Overflow::Visible);
    pointer(&btn);
    btn.set_halign(gtk::Align::Start);
    btn.set_valign(gtk::Align::Start);
    btn.set_margin_top((REPLY_NODE_Y as i32 - (REPLY_AVATAR + REPLY_AVATAR_RING) / 2).max(0));
    btn.set_can_focus(false);
    btn.set_child(Some(&author_avatar_widget(user, REPLY_AVATAR, true)));
    if let Some(author) = user {
        let handle = author.username.clone();
        let organization = author.is_organization();
        btn.connect_clicked(move |_| {
            emit_open_author_handle(&sender, handle.clone(), organization);
        });
    }
    btn.upcast()
}

fn reply_tombstone() -> gtk::Widget {
    let area = gtk::DrawingArea::new();
    area.set_content_width(REPLY_AVATAR);
    area.set_content_height(REPLY_AVATAR);
    area.set_halign(gtk::Align::Start);
    area.set_valign(gtk::Align::Start);
    area.set_margin_top((REPLY_NODE_Y as i32 - REPLY_AVATAR / 2).max(0));
    let (gr, gg, gb) = rail_gray(adw_is_dark());
    area.set_draw_func(move |_, cairo, width, height| {
        let cx = f64::from(width) / 2.0;
        let cy = f64::from(height) / 2.0;
        cairo.set_line_width(2.0);
        cairo.set_dash(&REPLY_DASH, 0.0);
        cairo.set_source_rgb(gr, gg, gb);
        cairo.arc(cx, cy, cx - 1.0, 0.0, std::f64::consts::TAU);
        cairo.stroke().ok();
        cairo.set_dash(&[], 0.0);
    });
    area.upcast()
}

fn rail_avatar_node(user: Option<&User>, sender: Sender<AppMsg>) -> gtk::Widget {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-rail-avatar");
    btn.set_overflow(gtk::Overflow::Visible);
    pointer(&btn);
    btn.set_halign(gtk::Align::Center);
    btn.set_valign(gtk::Align::Start);
    btn.set_margin_top(RAIL_AVATAR_TOP);
    btn.set_can_focus(false);
    btn.set_child(Some(&author_avatar_widget(user, RAIL_AVATAR, true)));
    if let Some(author) = user {
        let handle = author.username.clone();
        let organization = author.is_organization();
        btn.connect_clicked(move |_| {
            emit_open_author_handle(&sender, handle.clone(), organization);
        });
    }
    btn.upcast()
}

#[derive(Clone, Copy, Debug)]
pub enum RailKind {
    Commit {
        incoming: bool,
        terminator: bool,
        dashed_in: bool,
        reply_tail: bool,
    },
    Root,
    Day,
    Segment,
    Dashed,
    Nested {
        first: bool,
        continues: bool,
        spine: bool,
        depth: u8,
        parent: Option<(f64, f64, f64)>,
    },
}

#[allow(clippy::too_many_arguments)]
fn draw_reply_links(
    cairo: &gtk::cairo::Context,
    depth: u8,
    first: bool,
    continues: bool,
    spine: bool,
    height: f64,
    parent: (f64, f64, f64),
    previous: (f64, f64, f64),
    lane: (f64, f64, f64),
) {
    let spine_x = reply_spine_x(depth);
    let avatar_left = reply_avatar_left(depth);
    let avatar_cx = avatar_left + f64::from(REPLY_AVATAR) / 2.0;
    let elbow_end = (avatar_left - REPLY_ELBOW_GAP).max(spine_x + 1.0);
    cairo.set_line_width(1.0);
    cairo.set_dash(&REPLY_DASH, 0.0);
    cairo.set_line_cap(gtk::cairo::LineCap::Square);
    cairo.set_line_join(gtk::cairo::LineJoin::Round);
    if depth <= 1 {
        cairo.set_source_rgb(parent.0, parent.1, parent.2);
        draw_reply_elbow(cairo, spine_x, elbow_end);
        if continues {
            cairo.move_to(spine_x, REPLY_NODE_Y);
            cairo.line_to(spine_x, height);
            cairo.stroke().ok();
        }
    } else {
        cairo.set_source_rgb(parent.0, parent.1, parent.2);
        if first {
            draw_reply_elbow(cairo, spine_x, elbow_end);
            if continues {
                cairo.move_to(spine_x, REPLY_NODE_Y);
                cairo.line_to(spine_x, height);
                cairo.stroke().ok();
            }
        } else {
            cairo.move_to(spine_x, 0.0);
            cairo.line_to(spine_x, height);
            cairo.stroke().ok();
        }
        if !first {
            cairo.set_source_rgb(previous.0, previous.1, previous.2);
            cairo.move_to(avatar_cx, 0.0);
            cairo.line_to(avatar_cx, REPLY_LINK_TOP);
            cairo.stroke().ok();
        }
    }
    if spine || (depth > 1 && continues) {
        cairo.set_source_rgb(lane.0, lane.1, lane.2);
        cairo.move_to(avatar_cx, REPLY_LINK_RESUME.min(height));
        cairo.line_to(avatar_cx, height);
        cairo.stroke().ok();
    }
    cairo.set_dash(&[], 0.0);
}

fn draw_reply_elbow(cairo: &gtk::cairo::Context, spine_x: f64, elbow_end: f64) {
    let radius = ((elbow_end - spine_x) * 0.5).clamp(1.0, REPLY_ELBOW_RADIUS);
    cairo.move_to(spine_x, 0.0);
    cairo.line_to(spine_x, REPLY_NODE_Y - radius);
    cairo.arc_negative(
        spine_x + radius,
        REPLY_NODE_Y - radius,
        radius,
        std::f64::consts::PI,
        std::f64::consts::FRAC_PI_2,
    );
    cairo.line_to(elbow_end, REPLY_NODE_Y);
    cairo.stroke().ok();
}

#[derive(Clone, Copy)]
pub struct StagedPaint {
    pub lane: (f64, f64, f64),
    pub fill: f64,
    pub target: f64,
    /// Rounded-square ring when posting as an organization (#1662).
    pub square: bool,
    ticking: bool,
    last_us: i64,
}

impl Default for StagedPaint {
    fn default() -> Self {
        Self::new()
    }
}

impl StagedPaint {
    pub fn new() -> Self {
        let gray = rail_gray(adw_is_dark());
        Self {
            lane: gray,
            fill: 0.0,
            target: 0.0,
            square: false,
            ticking: false,
            last_us: 0,
        }
    }
}

pub fn bind_staged_rail(
    overlay: &gtk::Overlay,
    paint: &Rc<RefCell<StagedPaint>>,
) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.set_content_width(RAIL_WIDTH);
    area.set_content_height(64);
    area.set_hexpand(false);
    area.set_vexpand(true);
    area.set_valign(gtk::Align::Fill);
    area.add_css_class("dn-rail");
    let paint_draw = paint.clone();
    area.set_draw_func(move |_, cairo, width, height| {
        let paint = paint_draw.borrow();
        let dark = adw_is_dark();
        let (sr, sg, sb) = surface(dark);
        let (gr, gg, gb) = rail_gray(dark);
        let (lr, lg, lb) = paint.lane;
        let cx = f64::from(width) / 2.0;
        let h = f64::from(height);
        let node_y = RAIL_NODE_Y;
        cairo.set_line_width(2.0);
        cairo.set_dash(&[4.0, 4.0], 0.0);
        cairo.set_source_rgb(gr, gg, gb);
        cairo.move_to(cx, node_y);
        cairo.line_to(cx, h);
        cairo.stroke().ok();
        cairo.set_dash(&[], 0.0);
        cairo.set_source_rgb(sr, sg, sb);
        if paint.square {
            let pad = STAGED_RING + 2.0;
            rounded_rect(
                cairo,
                cx - pad,
                node_y - pad,
                pad * 2.0,
                pad * 2.0,
                STAGED_SQUARE_RADIUS + 2.0,
            );
            cairo.fill().ok();
        } else {
            cairo.arc(cx, node_y, STAGED_RING + 2.0, 0.0, std::f64::consts::TAU);
            cairo.fill().ok();
        }
        draw_staged_ring(cairo, cx, node_y, lr, lg, lb, paint.fill, paint.square);
    });
    overlay.set_child(Some(&area));
    overlay.set_overflow(gtk::Overflow::Visible);
    overlay.set_size_request(RAIL_WIDTH, -1);
    overlay.set_hexpand(false);
    overlay.set_vexpand(false);
    area
}

/// Corner radius for the org typing ring — matches web `rounded-lg` (8px).
const STAGED_SQUARE_RADIUS: f64 = 8.0;

fn staged_square_perimeter(half: f64, corner: f64) -> f64 {
    let corner = corner.min(half);
    8.0 * (half - corner) + std::f64::consts::TAU * corner
}

fn staged_square_path(cairo: &gtk::cairo::Context, cx: f64, cy: f64, half: f64, corner: f64) {
    let corner = corner.min(half);
    let x0 = cx - half;
    let y0 = cy - half;
    let x1 = cx + half;
    let y1 = cy + half;
    // Start at top centre, run clockwise (matches the person ring).
    cairo.new_path();
    cairo.move_to(cx, y0);
    cairo.line_to(x1 - corner, y0);
    cairo.arc(
        x1 - corner,
        y0 + corner,
        corner,
        -std::f64::consts::FRAC_PI_2,
        0.0,
    );
    cairo.line_to(x1, y1 - corner);
    cairo.arc(
        x1 - corner,
        y1 - corner,
        corner,
        0.0,
        std::f64::consts::FRAC_PI_2,
    );
    cairo.line_to(x0 + corner, y1);
    cairo.arc(
        x0 + corner,
        y1 - corner,
        corner,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cairo.line_to(x0, y0 + corner);
    cairo.arc(
        x0 + corner,
        y0 + corner,
        corner,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cairo.close_path();
}

#[allow(clippy::too_many_arguments)]
fn draw_staged_ring(
    cairo: &gtk::cairo::Context,
    cx: f64,
    cy: f64,
    r: f64,
    g: f64,
    b: f64,
    fill: f64,
    square: bool,
) {
    cairo.set_line_width(2.0);
    cairo.set_line_cap(gtk::cairo::LineCap::Butt);
    if square {
        let half = STAGED_RING;
        let corner = STAGED_SQUARE_RADIUS;
        let perimeter = staged_square_perimeter(half, corner);
        if fill <= 0.0 {
            cairo.set_dash(&[3.5, 3.5], 0.0);
            cairo.set_source_rgb(r, g, b);
            staged_square_path(cairo, cx, cy, half, corner);
            cairo.stroke().ok();
            cairo.set_dash(&[], 0.0);
            return;
        }
        if fill < 0.999 {
            cairo.set_dash(&[3.5, 3.5], 0.0);
            cairo.set_source_rgba(r, g, b, 0.35);
            staged_square_path(cairo, cx, cy, half, corner);
            cairo.stroke().ok();
            cairo.set_dash(&[], 0.0);
            cairo.set_line_cap(gtk::cairo::LineCap::Round);
            cairo.set_source_rgb(r, g, b);
            cairo.set_dash(&[fill * perimeter, perimeter], 0.0);
            staged_square_path(cairo, cx, cy, half, corner);
            cairo.stroke().ok();
            cairo.set_dash(&[], 0.0);
        } else {
            cairo.set_source_rgb(r, g, b);
            staged_square_path(cairo, cx, cy, half, corner);
            cairo.stroke().ok();
        }
        return;
    }
    let start = -std::f64::consts::FRAC_PI_2;
    if fill <= 0.0 {
        cairo.set_dash(&[3.5, 3.5], 0.0);
        cairo.set_source_rgb(r, g, b);
        cairo.arc(cx, cy, STAGED_RING, 0.0, std::f64::consts::TAU);
        cairo.stroke().ok();
        cairo.set_dash(&[], 0.0);
        return;
    }
    if fill < 0.999 {
        cairo.set_dash(&[3.5, 3.5], 0.0);
        cairo.set_source_rgba(r, g, b, 0.35);
        cairo.arc(cx, cy, STAGED_RING, 0.0, std::f64::consts::TAU);
        cairo.stroke().ok();
        cairo.set_dash(&[], 0.0);
        cairo.set_line_cap(gtk::cairo::LineCap::Round);
        cairo.set_source_rgb(r, g, b);
        cairo.arc(
            cx,
            cy,
            STAGED_RING,
            start,
            start + fill * std::f64::consts::TAU,
        );
        cairo.stroke().ok();
    } else {
        cairo.set_source_rgb(r, g, b);
        cairo.arc(cx, cy, STAGED_RING, 0.0, std::f64::consts::TAU);
        cairo.stroke().ok();
    }
}

pub fn set_staged_user(
    paint: &Rc<RefCell<StagedPaint>>,
    area: &gtk::DrawingArea,
    user: Option<&User>,
) {
    let dark = adw_is_dark();
    let mut paint = paint.borrow_mut();
    paint.lane = rgb(&lane_color(user, dark));
    paint.square = user.is_some_and(User::is_organization);
    area.queue_draw();
}

pub fn set_staged_fill(area: &gtk::DrawingArea, paint: &Rc<RefCell<StagedPaint>>, target: f64) {
    let target = target.clamp(0.0, 1.0);
    {
        let mut p = paint.borrow_mut();
        p.target = target;
        if (p.fill - target).abs() < 0.002 {
            p.fill = target;
            area.queue_draw();
            return;
        }
        if p.ticking {
            return;
        }
        p.ticking = true;
        p.last_us = 0;
    }
    let paint = paint.clone();
    area.add_tick_callback(move |area, clock| {
        let now = clock.frame_time();
        let mut p = paint.borrow_mut();
        if p.last_us == 0 {
            p.last_us = now;
            return glib::ControlFlow::Continue;
        }
        let dt = ((now - p.last_us) as f64 / 1_000_000.0).clamp(0.0, 0.05);
        p.last_us = now;
        let step = dt / 0.2;
        let delta = p.target - p.fill;
        if delta.abs() <= step {
            p.fill = p.target;
            p.ticking = false;
            area.queue_draw();
            glib::ControlFlow::Break
        } else {
            p.fill += delta.signum() * step;
            area.queue_draw();
            glib::ControlFlow::Continue
        }
    });
}

pub fn fill_avatar(box_: &gtk::Box, user: Option<&User>, size: i32, ring: bool) {
    let Some(user) = user else {
        while let Some(child) = box_.first_child() {
            box_.remove(&child);
        }
        return;
    };
    if rebind_avatar(box_, user, size) {
        return;
    }
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
    let avatar = avatar_widget(Some(user), size, ring);
    avatar.set_valign(gtk::Align::Center);
    box_.append(&avatar);
}

fn rebind_avatar(box_: &gtk::Box, user: &User, size: i32) -> bool {
    let Some(root) = box_.first_child() else {
        return false;
    };
    let url = user.avatar_src();
    let picture = find_widget::<gtk::Picture>(&root);
    // Photo faces use GtkPicture (org pattern). Initials-only AdwAvatar rebuilds
    // when a URL appears later.
    if url.is_some() && picture.is_none() {
        return false;
    }
    if let Some(av) = find_widget::<adw::Avatar>(&root) {
        av.set_text(Some(user.display_name()));
        av.set_size(size);
        av.set_size_request(size, size);
    } else if picture.is_none() {
        return false;
    }
    if let (Some(url), Some(picture)) = (url.as_deref(), picture) {
        picture.set_size_request(size, size);
        images::reapply_picture(&picture, url);
        images::bind_picture(&picture, Some(url));
    }
    true
}

fn find_widget<T: IsA<gtk::Widget>>(root: &gtk::Widget) -> Option<T> {
    if let Ok(found) = root.clone().downcast::<T>() {
        return Some(found);
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = find_widget::<T>(&widget) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

pub fn fill_author_avatar(box_: &gtk::Box, user: Option<&User>, size: i32, ring: bool) {
    if user.is_some_and(User::is_organization) {
        while let Some(child) = box_.first_child() {
            box_.remove(&child);
        }
        box_.append(&author_avatar_widget(user, size, ring));
        return;
    }
    fill_avatar(box_, user, size, ring);
}

pub fn author_avatar_widget(author: Option<&User>, size: i32, ring: bool) -> gtk::Widget {
    match author {
        Some(user) if user.is_organization() => {
            org_avatar_widget(&Organization::from_author(user), size, ring)
        }
        other => avatar_widget(other, size, ring),
    }
}

pub fn fill_author_menu(
    menu: &gtk::Popover,
    me: Option<&User>,
    orgs: &[User],
    selected: Option<&User>,
    sender: Sender<AppMsg>,
) {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list.add_css_class("dn-author-menu");
    if let Some(me) = me {
        let mine = selected.map(User::is_organization) != Some(true);
        list.append(&author_menu_row(
            me,
            mine,
            None,
            sender.clone(),
            menu.clone(),
        ));
    }
    for org in orgs {
        let active =
            selected.is_some_and(|selected| selected.username.eq_ignore_ascii_case(&org.username));
        list.append(&author_menu_row(
            org,
            active,
            Some(org.username.clone()),
            sender.clone(),
            menu.clone(),
        ));
    }
    menu.set_child(Some(&list));
}

fn author_menu_row(
    user: &User,
    active: bool,
    handle: Option<String>,
    sender: Sender<AppMsg>,
    menu: gtk::Popover,
) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-author-choice");
    if active {
        btn.add_css_class("active");
    }
    pointer(&btn);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    inner.append(&author_avatar_widget(Some(user), 24, false));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    col.append(&name);
    let at = gtk::Label::new(Some(&format!("@{}", user.username)));
    at.add_css_class("dn-handle");
    at.set_xalign(0.0);
    col.append(&at);
    inner.append(&col);
    btn.set_child(Some(&inner));
    btn.set_tooltip_text(Some(if handle.is_some() {
        "Post as this organization"
    } else {
        "Post as yourself"
    }));
    btn.connect_clicked(move |_| {
        menu.popdown();
        sender.emit(AppMsg::PostAs(handle.clone()));
    });
    btn
}

pub fn commits_label(n: i64) -> String {
    format!(
        "{} {}",
        format_count(n),
        if n == 1 { "commit" } else { "commits" }
    )
}

fn format_count(n: i64) -> String {
    if n <= 1000 {
        return n.to_string();
    }
    let n = n as f64;
    if n >= 1_000_000.0 {
        compact_count(n / 1_000_000.0, "m")
    } else {
        compact_count(n / 1_000.0, "k")
    }
}

fn compact_count(value: f64, suffix: &str) -> String {
    let rounded = (value * 10.0).round() / 10.0;
    if (rounded - rounded.trunc()).abs() < f64::EPSILON {
        format!("{}{suffix}", rounded as i64)
    } else {
        format!("{rounded:.1}{suffix}")
    }
}

pub fn org_avatar_widget(organization: &Organization, size: i32, ring: bool) -> gtk::Widget {
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    images::bind_picture(&picture, organization.avatar_url.as_deref());
    let face = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    face.add_css_class("dn-org-avatar");
    face.set_overflow(gtk::Overflow::Hidden);
    face.set_size_request(size, size);
    face.set_hexpand(false);
    face.set_vexpand(false);
    face.append(&picture);
    if ring {
        with_org_ring(
            face,
            size,
            &organization
                .lane
                .as_ref()
                .map(|lane| lane.css_color(adw_is_dark()))
                .unwrap_or_else(|| Lane::Palette(0).css_color(adw_is_dark())),
        )
    } else {
        face.upcast()
    }
}

fn with_org_ring(face: gtk::Box, size: i32, hex: &str) -> gtk::Widget {
    let pad = 8;
    let wrap = gtk::Overlay::new();
    wrap.add_css_class("dn-avatar-ring");
    wrap.set_halign(gtk::Align::Start);
    wrap.set_valign(gtk::Align::Start);
    wrap.set_overflow(gtk::Overflow::Visible);
    wrap.set_size_request(size + pad, size + pad);
    let ring = gtk::DrawingArea::new();
    let (lr, lg, lb) = rgb(hex);
    ring.set_draw_func(move |_, cairo, width, height| {
        let radius = 6.0;
        let inset = 1.0;
        cairo.set_line_width(2.0);
        cairo.set_source_rgb(lr, lg, lb);
        let w = f64::from(width) - inset * 2.0;
        let h = f64::from(height) - inset * 2.0;
        cairo.new_sub_path();
        cairo.arc(
            inset + w - radius,
            inset + radius,
            radius,
            -std::f64::consts::FRAC_PI_2,
            0.0,
        );
        cairo.arc(
            inset + w - radius,
            inset + h - radius,
            radius,
            0.0,
            std::f64::consts::FRAC_PI_2,
        );
        cairo.arc(
            inset + radius,
            inset + h - radius,
            radius,
            std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
        );
        cairo.arc(
            inset + radius,
            inset + radius,
            radius,
            std::f64::consts::PI,
            3.0 * std::f64::consts::FRAC_PI_2,
        );
        cairo.close_path();
        cairo.stroke().ok();
    });
    wrap.set_child(Some(&ring));
    face.set_halign(gtk::Align::Center);
    face.set_valign(gtk::Align::Center);
    wrap.add_overlay(&face);
    wrap.upcast()
}

pub fn avatar_widget(user: Option<&User>, size: i32, ring: bool) -> gtk::Widget {
    let name = user.map(User::display_name);
    let url = user.and_then(User::avatar_src);
    let face = match url.as_deref() {
        Some(url) => {
            // Same GtkPicture clip path as org avatars — AdwAvatar custom-image
            // stays blank on macOS Quartz. Initials sit underneath until the
            // photo paints (Picture is opaque once loaded).
            let overlay = gtk::Overlay::new();
            overlay.add_css_class("dn-avatar-face");
            overlay.set_overflow(gtk::Overflow::Hidden);
            overlay.set_size_request(size, size);
            overlay.set_hexpand(false);
            overlay.set_vexpand(false);
            let av = adw::Avatar::new(size, name, true);
            av.add_css_class("dn-avatar");
            av.set_size_request(size, size);
            overlay.set_child(Some(&av));
            let picture = gtk::Picture::new();
            picture.add_css_class("dn-avatar-photo");
            picture.set_content_fit(gtk::ContentFit::Cover);
            picture.set_can_shrink(true);
            picture.set_size_request(size, size);
            picture.set_halign(gtk::Align::Fill);
            picture.set_valign(gtk::Align::Fill);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            images::bind_picture(&picture, Some(url));
            let mapped = url.to_owned();
            picture.connect_map(move |picture| images::reapply_picture(picture, &mapped));
            overlay.add_overlay(&picture);
            overlay.upcast()
        }
        None => {
            let av = adw::Avatar::new(size, name, true);
            av.add_css_class("dn-avatar");
            av.set_size_request(size, size);
            av.upcast()
        }
    };

    if user.is_some_and(User::is_live) {
        return live_avatar_chrome(face, user);
    }
    if ring {
        with_lane_ring(face, size, &lane_color(user, adw_is_dark()))
    } else {
        face
    }
}

fn profile_picture(user: &User) -> gtk::Widget {
    let face = avatar_widget(Some(user), 80, true);
    let Some(url) = user
        .avatar_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return face;
    };
    let button = gtk::Button::new();
    button.add_css_class("flat");
    button.add_css_class("dn-profile-picture");
    button.set_has_frame(false);
    button.set_overflow(gtk::Overflow::Visible);
    button.set_cursor_from_name(Some("zoom-in"));
    button.set_tooltip_text(Some(&format!(
        "View {}'s profile picture",
        user.display_name()
    )));
    button.set_child(Some(&face));
    let id = user.id.clone();
    let name = user.display_name().to_owned();
    let url = large_avatar_url(url);
    button.connect_clicked(move |button| {
        present_avatar_lightbox(&id, &url, &name, Some(button.upcast_ref()));
    });
    button.upcast()
}

fn large_avatar_url(url: &str) -> String {
    let absolute = images::absolute_url(url).unwrap_or_else(|| url.to_owned());
    if absolute.contains("avatars.githubusercontent.com") || absolute.contains("?s=") {
        let base = absolute.split('?').next().unwrap_or(absolute.as_str());
        return format!("{base}?s=1024");
    }
    absolute
}

fn present_avatar_lightbox(id: &str, url: &str, name: &str, parent: Option<&gtk::Widget>) {
    let dialog = lightbox_dialog(
        vec![LightboxImage {
            id: id.to_owned(),
            url: url.to_owned(),
            description: Some(format!("{name}'s profile picture")),
        }],
        0,
        true,
    );
    dialog.present(parent);
}

fn with_lane_ring(face: impl IsA<gtk::Widget>, size: i32, hex: &str) -> gtk::Widget {
    let pad = 8;
    let wrap = gtk::Overlay::new();
    wrap.add_css_class("dn-avatar-ring");
    wrap.set_halign(gtk::Align::Start);
    wrap.set_valign(gtk::Align::Start);
    wrap.set_overflow(gtk::Overflow::Visible);
    wrap.set_size_request(size + pad, size + pad);
    let ring = gtk::DrawingArea::new();
    let (lr, lg, lb) = rgb(hex);
    ring.set_draw_func(move |_, cairo, width, height| {
        let cx = f64::from(width) / 2.0;
        let cy = f64::from(height) / 2.0;
        cairo.set_line_width(2.0);
        cairo.set_source_rgb(lr, lg, lb);
        cairo.arc(cx, cy, cx - 1.0, 0.0, std::f64::consts::TAU);
        cairo.stroke().ok();
    });
    wrap.set_child(Some(&ring));
    let face: gtk::Widget = face.upcast();
    face.set_halign(gtk::Align::Center);
    face.set_valign(gtk::Align::Center);
    wrap.add_overlay(&face);
    wrap.upcast()
}

fn live_avatar_chrome(face: impl IsA<gtk::Widget>, user: Option<&User>) -> gtk::Widget {
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-live-avatar-wrap");
    overlay.set_overflow(gtk::Overflow::Visible);
    overlay.set_valign(gtk::Align::Start);
    overlay.set_tooltip_text(Some(&format!(
        "{} is live",
        user.map(User::display_name).unwrap_or("This user")
    )));
    let ring = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    ring.add_css_class("dn-live-ring");
    ring.set_valign(gtk::Align::Center);
    ring.append(&face);
    overlay.set_child(Some(&ring));
    let badge = live_badge();
    badge.set_halign(gtk::Align::Center);
    badge.set_valign(gtk::Align::End);
    overlay.add_overlay(&badge);
    overlay.upcast()
}

struct GalleryImage<'a> {
    url: Option<&'a str>,
    width: Option<i32>,
    height: Option<i32>,
    description: Option<&'a str>,
    id: &'a str,
}

#[derive(Debug, Clone)]
struct LightboxImage {
    id: String,
    url: String,
    description: Option<String>,
}

fn commit_gallery(images: &[CommitImage]) -> gtk::Widget {
    image_gallery(images.iter().map(gallery_commit_image))
}

fn message_gallery(images: &[MessageImage]) -> gtk::Widget {
    image_gallery(images.iter().map(gallery_message_image))
}

fn gallery_commit_image(image: &CommitImage) -> GalleryImage<'_> {
    GalleryImage {
        url: image.url.as_deref(),
        width: image.width,
        height: image.height,
        description: image.description.as_deref(),
        id: image.id.as_str(),
    }
}

fn gallery_message_image(image: &MessageImage) -> GalleryImage<'_> {
    GalleryImage {
        url: image.url.as_deref(),
        width: image.width,
        height: image.height,
        description: image.description.as_deref(),
        id: image.id.as_str(),
    }
}

fn lightbox_slides(images: &[GalleryImage<'_>]) -> Vec<LightboxImage> {
    images.iter().filter_map(lightbox_from_gallery).collect()
}

fn lightbox_from_gallery(image: &GalleryImage<'_>) -> Option<LightboxImage> {
    Some(LightboxImage {
        id: image.id.to_owned(),
        url: images::absolute_url(image.url?)?,
        description: image
            .description
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned),
    })
}

fn lightbox_from_commit(images: &[CommitImage]) -> Vec<LightboxImage> {
    images
        .iter()
        .filter_map(|image| lightbox_from_gallery(&gallery_commit_image(image)))
        .collect()
}

fn image_gallery<'a>(images: impl IntoIterator<Item = GalleryImage<'a>>) -> gtk::Widget {
    let images: Vec<GalleryImage<'_>> = images.into_iter().take(3).collect();
    let slides = Rc::new(lightbox_slides(&images));
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
    wrap.add_css_class("dn-images");
    wrap.set_overflow(gtk::Overflow::Hidden);
    wrap.set_hexpand(true);
    wrap.set_halign(gtk::Align::Fill);
    if images.len() == 1 {
        wrap.add_css_class("dn-images-single");
        wrap.append(&single_image(&images[0], slides));
        return wrap.upcast();
    }
    wrap.add_css_class("dn-images-grid");
    wrap.set_size_request(-1, 288);
    let grid = gtk::Grid::new();
    grid.set_column_homogeneous(true);
    grid.set_row_homogeneous(true);
    grid.set_column_spacing(2);
    grid.set_row_spacing(2);
    grid.set_hexpand(true);
    grid.set_vexpand(true);
    grid.set_halign(gtk::Align::Fill);
    grid.set_valign(gtk::Align::Fill);
    match images.as_slice() {
        [first, second] => {
            grid.attach(&cover_tile(first, &slides), 0, 0, 1, 1);
            grid.attach(&cover_tile(second, &slides), 1, 0, 1, 1);
        }
        [first, second, third, ..] => {
            grid.attach(&cover_tile(first, &slides), 0, 0, 1, 2);
            grid.attach(&cover_tile(second, &slides), 1, 0, 1, 1);
            grid.attach(&cover_tile(third, &slides), 1, 1, 1, 1);
        }
        _ => {}
    }
    wrap.append(&grid);
    wrap.upcast()
}

fn single_image(image: &GalleryImage<'_>, slides: Rc<Vec<LightboxImage>>) -> gtk::AspectFrame {
    let width = image.width.unwrap_or(16);
    let height = image.height.unwrap_or(9);
    let ratio = images::capped_ratio(width, height);
    let reserved = images::reserved_height(width, height);
    let frame = gtk::AspectFrame::new(0.5, 0.5, ratio, false);
    frame.set_obey_child(false);
    frame.set_hexpand(true);
    frame.set_halign(gtk::Align::Fill);
    frame.set_size_request(-1, reserved);
    let pic = cover_picture();
    pic.set_size_request(-1, reserved);
    images::bind_fitted_picture(&pic, image.url, Some(&frame));
    if let Some(description) = image.description.filter(|value| !value.is_empty()) {
        pic.set_tooltip_text(Some(description));
    }
    open_lightbox_on_click(&pic, slides.clone(), lightbox_index(&slides, image.url));
    frame.set_child(Some(&pic));
    frame
}

fn cover_tile(image: &GalleryImage<'_>, slides: &Rc<Vec<LightboxImage>>) -> gtk::Picture {
    let pic = cover_picture();
    images::bind_picture(&pic, image.url);
    if let Some(description) = image.description.filter(|value| !value.is_empty()) {
        pic.set_tooltip_text(Some(description));
    }
    open_lightbox_on_click(&pic, slides.clone(), lightbox_index(slides, image.url));
    pic
}

fn lightbox_index(slides: &[LightboxImage], url: Option<&str>) -> Option<usize> {
    let url = images::absolute_url(url?)?;
    slides.iter().position(|slide| slide.url == url)
}

fn open_lightbox_on_click(
    widget: &impl IsA<gtk::Widget>,
    slides: Rc<Vec<LightboxImage>>,
    index: Option<usize>,
) {
    let Some(index) = index else {
        return;
    };
    if slides.is_empty() {
        return;
    }
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        present_lightbox(slides.as_ref().clone(), index, gesture.widget().as_ref());
    });
    widget.as_ref().add_controller(click);
    pointer(widget.as_ref());
}

fn lightbox_filename(id: &str) -> String {
    let stem: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    format!("{}.webp", if stem.is_empty() { "image" } else { &stem })
}

fn present_lightbox(images: Vec<LightboxImage>, index: usize, parent: Option<&gtk::Widget>) {
    if images.is_empty() {
        return;
    }
    let index = index.min(images.len() - 1);
    let dialog = lightbox_dialog(images, index, false);
    dialog.present(parent);
}

fn lightbox_dialog(images: Vec<LightboxImage>, index: usize, round: bool) -> adw::Dialog {
    let images = Rc::new(images);
    let index = Rc::new(RefCell::new(index));
    let caption_on = Rc::new(Cell::new(false));

    let dialog = adw::Dialog::new();
    dialog.set_title("Image");
    dialog.set_content_width(960);
    dialog.set_content_height(720);
    dialog.set_follows_content_size(false);
    dialog.add_css_class("dn-lightbox");
    if round {
        dialog.add_css_class("dn-lightbox-avatar");
    }

    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-lightbox-surface");
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    overlay.set_focusable(true);

    let picture = gtk::Picture::new();
    picture.add_css_class("dn-lightbox-image");
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_can_shrink(true);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    overlay.set_child(Some(&picture));

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    toolbar.set_halign(gtk::Align::Fill);
    toolbar.set_valign(gtk::Align::Start);
    toolbar.set_hexpand(true);
    toolbar.set_margin_top(12);
    toolbar.set_margin_start(12);
    toolbar.set_margin_end(12);
    let counter = gtk::Label::new(None);
    counter.add_css_class("dn-lightbox-counter");
    counter.set_xalign(0.0);
    counter.set_hexpand(true);
    toolbar.append(&counter);
    let download = icon_only_button("dn-download-symbolic", "Download", false);
    download.add_css_class("dn-lightbox-btn");
    toolbar.append(&download);
    let close = icon_only_button("dn-x-symbolic", "Close", false);
    close.add_css_class("dn-lightbox-btn");
    toolbar.append(&close);
    overlay.add_overlay(&toolbar);

    let prev = icon_only_button("dn-arrow-left-symbolic", "Previous image", false);
    prev.add_css_class("dn-lightbox-btn");
    prev.set_halign(gtk::Align::Start);
    prev.set_valign(gtk::Align::Center);
    prev.set_margin_start(12);
    overlay.add_overlay(&prev);

    let next = icon_only_button("dn-arrow-right-symbolic", "Next image", false);
    next.add_css_class("dn-lightbox-btn");
    next.set_halign(gtk::Align::End);
    next.set_valign(gtk::Align::Center);
    next.set_margin_end(12);
    overlay.add_overlay(&next);

    let footer = gtk::Box::new(gtk::Orientation::Vertical, 8);
    footer.set_halign(gtk::Align::Start);
    footer.set_valign(gtk::Align::End);
    footer.set_margin_bottom(16);
    footer.set_margin_start(16);
    footer.set_margin_end(16);
    let caption = gtk::Label::new(None);
    caption.add_css_class("dn-lightbox-caption");
    caption.set_wrap(true);
    caption.set_wrap_mode(pango::WrapMode::WordChar);
    caption.set_xalign(0.0);
    caption.set_max_width_chars(48);
    caption.set_selectable(true);
    footer.append(&caption);
    let alt = gtk::Button::with_label("ALT");
    alt.add_css_class("flat");
    alt.add_css_class("dn-lightbox-alt");
    alt.set_halign(gtk::Align::Start);
    pointer(&alt);
    footer.append(&alt);
    overlay.add_overlay(&footer);

    let paint = Rc::new({
        let images = images.clone();
        let index = index.clone();
        let caption_on = caption_on.clone();
        let picture = picture.clone();
        let counter = counter.clone();
        let prev = prev.clone();
        let next = next.clone();
        let caption = caption.clone();
        let alt = alt.clone();
        move || {
            let i = *index.borrow();
            let image = &images[i];
            picture.set_paintable(None::<&gtk::gdk::Paintable>);
            images::bind_picture(&picture, Some(&image.url));
            if images.len() > 1 {
                counter.set_label(&format!("{} / {}", i + 1, images.len()));
                counter.set_visible(true);
            } else {
                counter.set_visible(false);
            }
            let many = images.len() > 1;
            prev.set_visible(many);
            next.set_visible(many);
            prev.set_sensitive(i > 0);
            next.set_sensitive(i + 1 < images.len());
            let has_caption = image.description.is_some();
            alt.set_visible(has_caption);
            let show = has_caption && caption_on.get();
            caption.set_visible(show);
            caption.set_label(image.description.as_deref().unwrap_or(""));
        }
    });
    paint();

    let step = Rc::new({
        let index = index.clone();
        let images = images.clone();
        let caption_on = caption_on.clone();
        let paint = paint.clone();
        move |delta: i32| {
            let len = images.len() as i32;
            let next_i = (*index.borrow() as i32 + delta).clamp(0, len - 1) as usize;
            if next_i != *index.borrow() {
                *index.borrow_mut() = next_i;
                caption_on.set(false);
                paint();
            }
        }
    });
    prev.connect_clicked({
        let step = step.clone();
        move |_| step(-1)
    });
    next.connect_clicked({
        let step = step.clone();
        move |_| step(1)
    });
    alt.connect_clicked({
        let caption_on = caption_on.clone();
        let paint = paint.clone();
        move |_| {
            caption_on.set(!caption_on.get());
            paint();
        }
    });
    download.connect_clicked({
        let images = images.clone();
        let index = index.clone();
        move |_| {
            let i = *index.borrow();
            save_lightbox_image(&images[i]);
        }
    });
    let dialog_close = dialog.clone();
    close.connect_clicked(move |_| {
        dialog_close.close();
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let step_keys = step;
    let dialog_keys = dialog.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Left {
            step_keys(-1);
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::Right {
            step_keys(1);
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::Escape {
            dialog_keys.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(keys);
    dialog.set_child(Some(&overlay));
    let overlay_focus = overlay.clone();
    dialog.connect_map(move |dialog| {
        apply_pointer_cursors(dialog);
        overlay_focus.grab_focus();
    });
    dialog
}

fn save_lightbox_image(image: &LightboxImage) {
    let url = image.url.clone();
    let name = lightbox_filename(&image.id);
    let dialog = gtk::FileDialog::new();
    dialog.set_initial_name(Some(&name));
    dialog.save(
        toplevel().as_ref(),
        None::<&gtk::gio::Cancellable>,
        move |result| {
            let Ok(file) = result else {
                return;
            };
            images::fetch_into(&url, move |bytes| {
                let Some(bytes) = bytes else {
                    lightbox_toast("fatal: could not download the image");
                    return;
                };
                match file.replace_contents(
                    bytes.as_ref(),
                    None,
                    false,
                    gtk::gio::FileCreateFlags::REPLACE_DESTINATION,
                    None::<&gtk::gio::Cancellable>,
                ) {
                    Ok(_) => lightbox_toast("Image saved."),
                    Err(_) => lightbox_toast("fatal: could not write the image"),
                }
            });
        },
    );
}

fn lightbox_toast(text: &str) {
    if let Some(sender) = crate::APP_SENDER.get() {
        sender.emit(AppMsg::Toast(text.into()));
    }
}

fn cover_picture() -> gtk::Picture {
    let pic = gtk::Picture::new();
    pic.add_css_class("dn-image");
    pic.set_content_fit(gtk::ContentFit::Cover);
    pic.set_can_shrink(true);
    pic.set_hexpand(true);
    pic.set_vexpand(true);
    pic.set_halign(gtk::Align::Fill);
    pic.set_valign(gtk::Align::Fill);
    pic
}

fn open_on_click(widget: &impl IsA<gtk::Widget>, url: Option<&str>, sender: &Sender<AppMsg>) {
    let Some(url) = url.and_then(images::absolute_url) else {
        return;
    };
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let sender = sender.clone();
    click.connect_pressed(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        sender.emit(AppMsg::OpenWeb(url.clone()));
    });
    widget.as_ref().add_controller(click);
    pointer(widget.as_ref());
}

fn handle_dot(user: Option<&User>) -> gtk::DrawingArea {
    let dot = gtk::DrawingArea::new();
    dot.set_content_width(8);
    dot.set_content_height(8);
    dot.set_valign(gtk::Align::Center);
    let (lr, lg, lb) = rgb(&lane_color(user, adw_is_dark()));
    dot.set_draw_func(move |_, cairo, width, height| {
        cairo.set_source_rgb(lr, lg, lb);
        cairo.arc(
            f64::from(width) / 2.0,
            f64::from(height) / 2.0,
            4.0,
            0.0,
            std::f64::consts::TAU,
        );
        let _ = cairo.fill();
    });
    dot
}

fn commit_display_body<'a>(commit: &'a Commit, ctx: &'a FeedCtx) -> Option<&'a str> {
    if shows_commit_translation(commit, ctx) {
        if let Some(body) = ctx
            .translations
            .get(&commit.id)
            .and_then(|translation| translation.body.as_deref())
            .filter(|body| !body.is_empty())
        {
            return Some(body);
        }
    }
    commit.body.as_deref().filter(|body| !body.is_empty())
}

fn shows_commit_translation(commit: &Commit, ctx: &FeedCtx) -> bool {
    if ctx.showing_original.contains(&commit.id) {
        return false;
    }
    ctx.translations
        .get(&commit.id)
        .is_some_and(CommitTranslation::shows_translation)
        && (ctx.automatic_translation || ctx.requested_translation.contains(&commit.id))
}

fn shows_commit_translate(commit: &Commit, ctx: &FeedCtx) -> bool {
    if commit.body.as_ref().is_none_or(|body| body.is_empty())
        || commit.is_own(ctx.me_id.as_deref())
    {
        return false;
    }
    if shows_commit_translation(commit, ctx) {
        return false;
    }
    if ctx.automatic_translation
        && !ctx.showing_original.contains(&commit.id)
        && ctx.translation_loading.contains(&commit.id)
    {
        return false;
    }
    ctx.translations
        .get(&commit.id)
        .is_none_or(|translation| translation.available || translation.body.is_none())
}

fn translation_notice(commit: &Commit, ctx: &FeedCtx) -> Option<gtk::Box> {
    if !shows_commit_translation(commit, ctx) {
        return None;
    }
    let translation = ctx.translations.get(&commit.id)?;
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("dn-translation-notice");
    let from = translation
        .source_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("another language");
    let label = gtk::Label::new(Some(&format!("Translated from {from}")));
    label.add_css_class("dn-muted");
    label.set_xalign(0.0);
    row.append(&label);
    let dot = gtk::Label::new(Some("·"));
    dot.add_css_class("dn-muted");
    row.append(&dot);
    let original = gtk::Button::with_label("Show original");
    original.add_css_class("flat");
    original.add_css_class("dn-text-btn");
    original.add_css_class("dn-translation-original");
    pointer(&original);
    let id = commit.id.clone();
    let sender = ctx.sender.clone();
    original.connect_clicked(move |_| {
        sender.emit(AppMsg::ShowOriginal(id.clone()));
    });
    row.append(&original);
    Some(row)
}

pub fn commit_row(
    commit: &Commit,
    previous_lane: Option<&str>,
    ctx: &FeedCtx,
    chrome: CommitChrome,
    thread_root: Option<&str>,
) -> gtk::ListBoxRow {
    let sender = ctx.sender.clone();
    let row = gtk::ListBoxRow::new();
    row.add_css_class("dn-commit-row");
    row.add_css_class("dn-commit");
    row.set_overflow(gtk::Overflow::Visible);
    row.set_widget_name(&format!("commit-{}", commit.id));
    row.set_activatable(true);
    row.set_focusable(true);
    pointer(&row);
    let flattened = chrome.depth > MAX_THREAD_DEPTH;
    let depth = chrome.depth.min(MAX_THREAD_DEPTH);

    let dark = adw_is_dark();
    let color = lane_color(commit.author.as_ref(), dark);
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer.set_overflow(gtk::Overflow::Visible);

    if commit.is_deleted() {
        if depth > 0 {
            append_reply_rail(
                &outer,
                "#d3d7dd",
                previous_lane,
                depth,
                flattened,
                chrome,
                &reply_tombstone(),
            );
        } else {
            outer.append(&rail(
                "#d3d7dd",
                previous_lane,
                chrome.commit_kind(previous_lane.is_some()),
            ));
        }
        let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
        content.add_css_class("dn-commit-content");
        if depth > 0 {
            content.add_css_class("dn-reply-content");
        }
        content.set_hexpand(true);
        let label = gtk::Label::new(Some(if depth > 0 {
            "[deleted]  This commit was deleted."
        } else {
            "rm → /dev/null  This commit was deleted."
        }));
        label.add_css_class("dn-muted");
        label.add_css_class("dn-mono");
        label.set_xalign(0.0);
        content.append(&label);
        if commit.replies_count.unwrap_or(0) > 0 {
            content.append(&replies_button(
                commit,
                sender.clone(),
                ctx.expanded.contains(&commit.id),
            ));
        }
        outer.append(&content);
        row.set_child(Some(&outer));
        tag_feed_hover(&row, commit, ctx, thread_root);
        return row;
    }

    if depth > 0 {
        let avatar = reply_avatar_node(commit.author.as_ref(), sender.clone());
        if let (Some(enabled), Some(author)) = (ctx.hover.as_ref(), commit.author.as_ref()) {
            bind_author_hover(&avatar, &author.id, enabled.clone());
        }
        append_reply_rail(
            &outer,
            &color,
            previous_lane,
            depth,
            flattened,
            chrome,
            &avatar,
        );
    } else {
        let rail = commit_rail(
            &color,
            previous_lane,
            chrome.commit_kind(previous_lane.is_some()),
            commit.author.as_ref(),
            chrome.grouped,
            sender.clone(),
        );
        if let (Some(enabled), Some(author)) = (ctx.hover.as_ref(), commit.author.as_ref()) {
            bind_author_hover(&rail, &author.id, enabled.clone());
        }
        outer.append(&rail);
    }

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.add_css_class("dn-commit-content");
    if depth > 0 {
        content.add_css_class("dn-reply-content");
    }
    content.set_hexpand(true);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);

    let names = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    names.set_hexpand(true);
    if let Some(author) = &commit.author {
        let identity = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        pointer(&identity);
        let name = gtk::Label::new(Some(author.display_name()));
        name.set_xalign(0.0);
        name.add_css_class("dn-name");
        identity.append(&name);
        let handle = gtk::Label::new(Some(&format!("@{}", author.username)));
        handle.add_css_class("dn-handle");
        identity.append(&handle);
        let handle = author.username.clone();
        let organization = author.is_organization();
        let profile_sender = sender.clone();
        let click = gtk::GestureClick::new();
        click.connect_released(move |_, _, _, _| {
            emit_open_author_handle(&profile_sender, handle.clone(), organization);
        });
        identity.add_controller(click);
        if let Some(enabled) = ctx.hover.as_ref() {
            bind_author_hover(&identity, &author.id, enabled.clone());
        }
        bind_user_preview(&identity, author, ctx);
        names.append(&identity);
        let sep = gtk::Label::new(Some("・"));
        sep.add_css_class("dn-mono");
        sep.add_css_class("dn-muted");
        names.append(&sep);
    }
    names.append(&commit_time_label(commit));
    names.append(&commit_hash_link(commit, sender.clone()));
    header.append(&names);
    content.append(&header);

    // Deep nesting, profile replies, and guild-board matching replies (#1677)
    // all surface parent context when the API embeds `parent`.
    if flattened || (chrome.depth == 0 && commit.parent_id.is_some()) {
        let handle = commit
            .parent
            .as_ref()
            .and_then(|parent| parent.author.as_ref())
            .map(|user| format!("@{}", user.username))
            .unwrap_or_else(|| "[deleted]".into());
        let reply_to = gtk::Label::new(Some(&format!("↳ replying to {handle}")));
        reply_to.add_css_class("dn-mono");
        reply_to.add_css_class("dn-muted");
        reply_to.set_xalign(0.0);
        content.append(&reply_to);
    }

    if let Some(notice) = commit_guild_notice(commit, ctx) {
        content.append(&notice);
    }

    if let Some(body) = commit_display_body(commit, ctx) {
        let class = if chrome.focused {
            "dn-body dn-body-focus"
        } else {
            "dn-body"
        };
        let mentions = body::CapturedMentions::from_commit(commit);
        content.append(&if chrome.focused {
            body::body_widget(body, class, mentions, Some(&sender), ctx.pasteis_mode)
        } else {
            body::folded_body_widget(body, class, mentions, Some(&sender), ctx.pasteis_mode)
        });
        if let Some(notice) = translation_notice(commit, ctx) {
            content.append(&notice);
        }
    }

    if !commit.images.is_empty() {
        content.append(&commit_gallery(&commit.images));
    }

    if let Some(poll) = &commit.poll {
        content.append(&commit_poll_widget(
            commit,
            poll,
            ctx.me_id.as_deref(),
            &ctx.org_ids,
            ctx.sender.clone(),
            false,
        ));
    }

    if let Some(preview) = &commit.link_preview {
        content.append(&link_preview_widget(
            preview,
            Some(commit.id.as_str()),
            sender.clone(),
        ));
    }

    if commit.quoted_commit_id.is_some() {
        content.append(&quoted_commit_widget(
            commit.quoted_commit.as_deref(),
            sender.clone(),
        ));
    }

    if shows_thread_link(commit, chrome) {
        content.append(&show_thread_button(
            commit,
            sender.clone(),
            board_matching_reply(commit, chrome.depth),
        ));
    }

    content.append(&commit_actions(commit, ctx, chrome.focused));

    outer.append(&content);
    row.set_child(Some(&outer));

    let id = commit.id.clone();
    let open_sender = sender.clone();
    row.connect_activate(move |_| {
        open_sender.emit(AppMsg::OpenCommit(id.clone()));
    });
    tag_feed_hover(&row, commit, ctx, thread_root);
    row
}

fn board_matching_reply(commit: &Commit, depth: u8) -> bool {
    depth == 0 && commit.parent_id.as_deref().is_some_and(|id| !id.is_empty())
}

fn shows_thread_link(commit: &Commit, chrome: CommitChrome) -> bool {
    if chrome.focused || commit.is_deleted() {
        return false;
    }
    board_matching_reply(commit, chrome.depth)
        || commit
            .continuation_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        || commit.replies_count.unwrap_or(0) > 1
}

fn commit_hash_link(commit: &Commit, sender: Sender<AppMsg>) -> gtk::Widget {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-commit-hash");
    btn.set_has_frame(false);
    btn.set_hexpand(true);
    btn.set_halign(gtk::Align::Fill);
    pointer(&btn);
    let hash = gtk::Label::new(Some(&short_hash(commit)));
    hash.add_css_class("dn-mono");
    hash.add_css_class("dn-muted");
    hash.set_xalign(1.0);
    hash.set_hexpand(true);
    btn.set_child(Some(&hash));
    btn.set_tooltip_text(Some(&format!("Commit {}", commit.id)));
    let id = commit.id.clone();
    btn.connect_clicked(move |_| {
        sender.emit(AppMsg::OpenCommit(id.clone()));
    });
    btn.upcast()
}

fn show_thread_button(commit: &Commit, sender: Sender<AppMsg>, full_thread: bool) -> gtk::Button {
    let label = if full_thread {
        "View full thread"
    } else {
        "Show thread"
    };
    let btn = icon_button(
        Some("dn-list-tree-symbolic"),
        false,
        label,
        16,
        &["flat", "dn-show-thread"],
    );
    btn.set_halign(gtk::Align::Start);
    btn.set_has_frame(false);
    if full_thread {
        btn.set_tooltip_text(Some("Open this reply in its full conversation"));
    } else if let Some(author) = &commit.author {
        btn.set_tooltip_text(Some(&format!("Show thread by @{}", author.username)));
    }
    let id = commit.id.clone();
    btn.connect_clicked(move |_| {
        sender.emit(AppMsg::OpenCommit(id.clone()));
    });
    btn
}

fn action_btn(icon: &str, label: &str) -> gtk::Button {
    icon_button(Some(icon), false, label, 16, &["flat", "dn-action"])
}

fn pastel_btn(count: i64) -> gtk::Button {
    icon_button(
        None,
        true,
        &count.to_string(),
        16,
        &["flat", "dn-action", "dn-pastel"],
    )
}

fn icon_button(
    icon: Option<&str>,
    pastel: bool,
    label: &str,
    icon_size: i32,
    classes: &[&str],
) -> gtk::Button {
    let btn = gtk::Button::new();
    for class in classes {
        btn.add_css_class(class);
    }
    pointer(&btn);
    btn.set_child(Some(&icon_label(icon, pastel, label, icon_size)));
    btn
}

fn icon_label(icon: Option<&str>, pastel: bool, label: &str, icon_size: i32) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_halign(gtk::Align::Center);
    if pastel {
        row.append(&pastel_icon(icon_size));
    } else if let Some(name) = icon {
        row.append(&named_icon(name, icon_size));
    }
    if !label.is_empty() {
        row.append(&gtk::Label::new(Some(label)));
    }
    row
}

fn star_child(starred: bool, count: i64) -> gtk::Box {
    let icon = if starred {
        "dn-star-filled-symbolic"
    } else {
        "dn-star-symbolic"
    };
    let text = if count > 0 {
        count.to_string()
    } else {
        String::new()
    };
    icon_label(Some(icon), false, &text, 16)
}

fn paint_star(btn: &gtk::Button, starred: bool, count: i64) {
    if starred {
        btn.add_css_class("starred");
    } else {
        btn.remove_css_class("starred");
    }
    btn.set_child(Some(&star_child(starred, count)));
}

fn commit_actions(commit: &Commit, ctx: &FeedCtx, focused: bool) -> gtk::Box {
    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    meta.add_css_class("dn-actions");
    let (starred, count) = ctx.stars.get(&commit.id).copied().unwrap_or((
        commit.starred.unwrap_or(false),
        commit.stars_count.unwrap_or(0),
    ));
    let star = gtk::Button::new();
    star.add_css_class("flat");
    star.add_css_class("dn-action");
    star.add_css_class("dn-star");
    pointer(&star);
    paint_star(&star, starred, count);
    let own = commit.is_own(ctx.me_id.as_deref());
    let owned = commit.is_owned_by(ctx.me_id.as_deref(), &ctx.org_ids);
    if own {
        if count > 0 {
            star.set_tooltip_text(Some("Starred by"));
            let id = commit.id.clone();
            let star_sender = ctx.sender.clone();
            star.connect_clicked(move |_| {
                star_sender.emit(AppMsg::OpenStargazers {
                    commit_id: id.clone(),
                    count,
                });
            });
        } else {
            star.set_sensitive(false);
            star.add_css_class("dn-star-own");
            star.set_tooltip_text(Some("You can't star your own commit"));
        }
    } else if owned {
        star.set_sensitive(false);
        star.add_css_class("dn-star-own");
        star.set_tooltip_text(Some("You can't star your own commit"));
    } else {
        let id = commit.id.clone();
        let star_sender = ctx.sender.clone();
        let starred_cell = Rc::new(Cell::new(starred));
        let count_cell = Rc::new(Cell::new(count));
        star.connect_clicked(move |btn| {
            let next = !starred_cell.get();
            let next_count = if next {
                count_cell.get() + 1
            } else {
                count_cell.get().saturating_sub(1)
            };
            starred_cell.set(next);
            count_cell.set(next_count);
            paint_star(btn, next, next_count);
            star_sender.emit(AppMsg::ToggleStar(id.clone(), next, next_count));
        });
    }
    meta.append(&star);

    if ctx.pasteis_mode && !commit.is_organization() {
        let n = ctx
            .pasteis
            .get(&commit.id)
            .copied()
            .or(commit.pasteis_count)
            .unwrap_or(0);
        let pastel = pastel_btn(n);
        if owned {
            pastel.set_tooltip_text(Some(&if n == 0 {
                "No pastéis yet".into()
            } else if n == 1 {
                "1 pastel, show who gave them".into()
            } else {
                format!("{n} pastéis, show who gave them")
            }));
            if n == 0 {
                pastel.set_sensitive(false);
            } else {
                let id = commit.id.clone();
                let sender = ctx.sender.clone();
                pastel.connect_clicked(move |_| {
                    sender.emit(AppMsg::OpenPastelGivers {
                        commit_id: id.clone(),
                        count: n,
                    });
                });
            }
        } else {
            pastel.set_tooltip_text(Some(&pastel_award_tooltip(
                n,
                ctx.pasteis_remaining,
                ctx.timezone.as_deref(),
            )));
            let read_only = commit
                .status
                .as_deref()
                .is_some_and(|status| status != "approved")
                || commit.author_id().is_none();
            if read_only {
                pastel.set_sensitive(false);
            } else {
                let id = commit.id.clone();
                let sender = ctx.sender.clone();
                let count = Rc::new(Cell::new(n));
                pastel.connect_clicked(move |btn| {
                    let next = count.get() + 1;
                    count.set(next);
                    btn.set_child(Some(&icon_label(None, true, &next.to_string(), 16)));
                    sender.emit(AppMsg::GivePastel(id.clone()));
                });
            }
        }
        meta.append(&pastel);
    }

    let quote = action_btn("dn-quote-symbolic", "Quote");
    let quoted = commit.clone();
    let quote_sender = ctx.sender.clone();
    quote.connect_clicked(move |_| {
        quote_sender.emit(AppMsg::StartQuote(quoted.clone()));
    });
    meta.append(&quote);

    let reply = action_btn("dn-message-square-reply-symbolic", "Reply");
    let id = commit.id.clone();
    let reply_sender = ctx.sender.clone();
    reply.connect_clicked(move |_| {
        reply_sender.emit(AppMsg::ReplyTo(id.clone()));
    });
    meta.append(&reply);

    if shows_commit_translate(commit, ctx) {
        let translate = action_btn("dn-languages-symbolic", "Translate");
        let loading = ctx.translation_loading.contains(&commit.id);
        translate.set_sensitive(!loading);
        translate.set_tooltip_text(Some(if loading {
            "Translating commit"
        } else {
            "Translate commit"
        }));
        let id = commit.id.clone();
        let translate_sender = ctx.sender.clone();
        translate.connect_clicked(move |_| {
            translate_sender.emit(AppMsg::TranslateCommit(id.clone()));
        });
        meta.append(&translate);
    }

    let replies = commit.replies_count.unwrap_or(0);
    if replies > 0 {
        meta.append(&replies_button(
            commit,
            ctx.sender.clone(),
            ctx.expanded.contains(&commit.id),
        ));
    } else if focused {
        let none = gtk::Label::new(Some("No replies yet"));
        none.add_css_class("dn-muted");
        none.add_css_class("dn-mono");
        meta.append(&none);
    }

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    meta.append(&spacer);

    meta.append(&commit_more_menu(commit, ctx));
    meta
}

fn commit_more_menu(commit: &Commit, ctx: &FeedCtx) -> gtk::MenuButton {
    let more = gtk::MenuButton::new();
    more.add_css_class("flat");
    more.add_css_class("dn-icon-btn");
    more.add_css_class("dn-action");
    more.add_css_class("dn-secondary");
    more.set_icon_name("dn-ellipsis-symbolic");
    more.set_tooltip_text(Some("More"));
    more.set_always_show_arrow(false);
    more.set_halign(gtk::Align::End);
    more.set_valign(gtk::Align::Center);
    pointer(&more);
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list.set_margin_top(4);
    list.set_margin_bottom(4);
    list.set_margin_start(4);
    list.set_margin_end(4);
    list.set_size_request(220, -1);

    let id = commit.id.clone();
    list.append(&user_menu_item(
        "dn-link-symbolic",
        "Copy link",
        {
            let sender = ctx.sender.clone();
            move || sender.emit(AppMsg::CopyPermalink(id.clone()))
        },
        &popover,
    ));

    if ctx.remotes_on && ctx.me_id.is_some() && !commit.is_deleted() {
        list.append(&user_menu_item(
            "dn-share-2-symbolic",
            "Send in Remotes",
            {
                let sender = ctx.sender.clone();
                let id = commit.id.clone();
                move || sender.emit(AppMsg::ShareCommit(id.clone()))
            },
            &popover,
        ));
    }

    let own = commit.is_own(ctx.me_id.as_deref()) && !commit.is_deleted();
    if own {
        let pinned = commit.is_pinned.unwrap_or(false);
        list.append(&user_menu_item(
            "dn-pin-symbolic",
            if pinned {
                "Unpin from profile"
            } else {
                "Pin to profile"
            },
            {
                let sender = ctx.sender.clone();
                let id = commit.id.clone();
                move || sender.emit(AppMsg::TogglePinCommit(id.clone(), !pinned))
            },
            &popover,
        ));
    }

    // Only top-level board commits can be pinned (#1677 / #1629).
    if let Some(guild) = ctx.guild_moderate.as_ref().filter(|_| {
        !commit.is_deleted() && commit.parent_id.as_deref().is_none_or(|id| id.is_empty())
    }) {
        let board_pinned = ctx
            .guild_pinned_id
            .as_deref()
            .is_some_and(|id| id == commit.id);
        list.append(&user_menu_item(
            "dn-pin-symbolic",
            if board_pinned {
                "Unpin from board"
            } else {
                "Pin to board"
            },
            {
                let sender = ctx.sender.clone();
                let handle = guild.clone();
                let id = commit.id.clone();
                move || {
                    sender.emit(AppMsg::ToggleGuildPin {
                        handle: handle.clone(),
                        commit_id: id.clone(),
                        pin: !board_pinned,
                    })
                }
            },
            &popover,
        ));
    }

    let author = commit
        .author
        .as_ref()
        .filter(|author| !author.is_organization());
    let other = author.filter(|author| {
        ctx.me_id
            .as_deref()
            .is_none_or(|me| me != author.id.as_str())
    });
    if let Some(author) = other {
        list.append(&menu_separator());
        let preview = ctx
            .user_card
            .as_ref()
            .and_then(|card| card.cached(&author.username));
        if preview.is_none() {
            ctx.sender
                .emit(AppMsg::PreviewUser(author.username.clone()));
        }
        let following = preview
            .as_ref()
            .map(|preview| preview.is_following)
            .unwrap_or_else(|| {
                ctx.following
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&author.username))
            });
        let muting = preview.as_ref().is_some_and(|preview| preview.is_muting);
        let blocking = preview.as_ref().is_some_and(|preview| preview.is_blocking);
        if !blocking {
            list.append(&user_menu_item(
                if following {
                    "dn-user-minus-symbolic"
                } else {
                    "dn-user-plus-symbolic"
                },
                &format!(
                    "{} @{}",
                    if following { "Unfollow" } else { "Follow" },
                    author.username
                ),
                {
                    let sender = ctx.sender.clone();
                    let username = author.username.clone();
                    move || sender.emit(AppMsg::FollowUser(username.clone(), !following))
                },
                &popover,
            ));
        }
        if ctx.me_id.is_some() {
            list.append(&user_menu_item(
                "dn-volume-x-symbolic",
                &format!(
                    "{} @{}",
                    if muting { "Unmute" } else { "Mute" },
                    author.username
                ),
                {
                    let sender = ctx.sender.clone();
                    let username = author.username.clone();
                    move || {
                        if muting {
                            sender.emit(AppMsg::Unmute(username.clone()));
                        } else {
                            sender.emit(AppMsg::MuteUser(username.clone()));
                        }
                    }
                },
                &popover,
            ));
            let block = user_menu_item(
                "dn-ban-symbolic",
                &format!(
                    "{} @{}",
                    if blocking { "Unblock" } else { "Block" },
                    author.username
                ),
                {
                    let sender = ctx.sender.clone();
                    let username = author.username.clone();
                    move || {
                        if blocking {
                            sender.emit(AppMsg::Unblock(username.clone()));
                        } else {
                            sender.emit(AppMsg::ConfirmBlockUser(username.clone()));
                        }
                    }
                },
                &popover,
            );
            if !blocking {
                block.add_css_class("dn-destructive-item");
            }
            list.append(&block);
        }
    }

    let reportable = can_report(commit, ctx.me_id.as_deref(), &ctx.org_ids);
    let deletable = commit.is_own(ctx.me_id.as_deref()) && !commit.is_deleted();
    if reportable || deletable {
        list.append(&menu_separator());
    }
    if reportable {
        list.append(&user_menu_item(
            "dn-flag-symbolic",
            "Report commit",
            {
                let sender = ctx.sender.clone();
                let reported = commit.clone();
                move || sender.emit(AppMsg::ReportCommit(reported.clone()))
            },
            &popover,
        ));
    }
    if deletable {
        let item = user_menu_item(
            "dn-trash-2-symbolic",
            "Delete commit",
            {
                let sender = ctx.sender.clone();
                let id = commit.id.clone();
                move || sender.emit(AppMsg::ConfirmDeleteCommit(id.clone()))
            },
            &popover,
        );
        item.add_css_class("dn-destructive-item");
        list.append(&item);
    }

    popover.set_child(Some(&list));
    more.set_popover(Some(&popover));
    more
}

fn can_report(commit: &Commit, me_id: Option<&str>, org_ids: &[String]) -> bool {
    me_id.is_some()
        && !commit.is_owned_by(me_id, org_ids)
        && !commit.is_deleted()
        && commit.status.as_deref().unwrap_or("approved") == "approved"
}

fn replies_button(commit: &Commit, sender: Sender<AppMsg>, expanded: bool) -> gtk::Button {
    let n = commit.replies_count.unwrap_or(0);
    let label = if expanded {
        "Hide replies".into()
    } else if n == 1 {
        "1 reply".into()
    } else {
        format!("{n} replies")
    };
    let btn = action_btn("dn-corner-down-right-symbolic", &label);
    btn.add_css_class("dn-replies");
    let id = commit.id.clone();
    btn.connect_clicked(move |_| {
        sender.emit(AppMsg::ToggleReplies(id.clone()));
    });
    btn
}

fn commit_guild_notice(commit: &Commit, ctx: &FeedCtx) -> Option<gtk::Widget> {
    let lane = lane_color(commit.author.as_ref(), adw_is_dark());
    if let Some(handle) = commit
        .joined_guild
        .as_deref()
        .map(str::trim)
        .filter(|handle| !handle.is_empty())
    {
        let guild = commit
            .guild
            .as_ref()
            .filter(|guild| guild.handle.eq_ignore_ascii_case(handle))
            .cloned()
            .unwrap_or_else(|| GuildLabel {
                handle: handle.to_owned(),
                name: handle.to_owned(),
                ..GuildLabel::default()
            });
        return Some(guild_notice_row(
            "because you joined",
            &guild,
            None,
            &lane,
            ctx.sender.clone(),
        ));
    }
    let handle = commit.board_guild_handle()?;
    let guild = commit.guild.clone().unwrap_or_else(|| GuildLabel {
        handle: handle.to_owned(),
        name: handle.to_owned(),
        ..GuildLabel::default()
    });
    Some(guild_notice_row(
        "posted in",
        &guild,
        Some("· not shown in general logs"),
        &lane,
        ctx.sender.clone(),
    ))
}

fn guild_notice_row(
    prefix: &str,
    guild: &GuildLabel,
    suffix: Option<&str>,
    lane_hex: &str,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row.add_css_class("dn-guild-notice");
    let lead = gtk::Label::new(Some(prefix));
    lead.add_css_class("dn-muted");
    lead.set_xalign(0.0);
    row.append(&lead);
    let tag = gtk::Button::new();
    tag.add_css_class("flat");
    tag.add_css_class("dn-guild-hashtag");
    tag.set_halign(gtk::Align::Start);
    pointer(&tag);
    let chip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    chip.set_valign(gtk::Align::Center);
    chip.append(&guild_avatar_with_lane(guild, 12, lane_hex));
    let title = if guild.name.trim().is_empty() {
        format!("#{}", guild.handle)
    } else {
        guild.name.clone()
    };
    let label = gtk::Label::new(Some(&title));
    label.set_xalign(0.0);
    chip.append(&label);
    tag.set_child(Some(&chip));
    let open = guild.handle.trim().trim_start_matches('#').to_owned();
    tag.connect_clicked(move |_| sender.emit(AppMsg::OpenGuild(open.clone())));
    row.append(&tag);
    if let Some(suffix) = suffix {
        let trail = gtk::Label::new(Some(suffix));
        trail.add_css_class("dn-muted");
        trail.set_xalign(0.0);
        row.append(&trail);
    }
    row.upcast()
}

fn guild_avatar_with_lane(guild: &GuildLabel, size: i32, lane_hex: &str) -> gtk::Widget {
    // Match RailAvatar: lane-colored ring around the face with a little inset.
    let inset = 2;
    let stroke = 2.0;
    let outer = size + inset * 2 + stroke as i32 * 2;
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-guild-lane-ring");
    overlay.set_size_request(outer, outer);
    overlay.set_halign(gtk::Align::Center);
    overlay.set_valign(gtk::Align::Center);
    overlay.set_hexpand(false);
    overlay.set_vexpand(false);
    let (lr, lg, lb) = rgb(lane_hex);
    let ring = gtk::DrawingArea::new();
    ring.set_content_width(outer);
    ring.set_content_height(outer);
    ring.set_can_target(false);
    ring.set_draw_func(move |_, cairo, width, height| {
        let w = f64::from(width);
        let h = f64::from(height);
        let radius = 3.5;
        let half = stroke / 2.0;
        cairo.set_line_width(stroke);
        cairo.set_source_rgb(lr, lg, lb);
        rounded_rect(cairo, half, half, w - stroke, h - stroke, radius);
        cairo.stroke().ok();
    });
    overlay.set_child(Some(&ring));
    let face = guild_avatar_widget(&guild.as_guild(), size);
    face.set_halign(gtk::Align::Center);
    face.set_valign(gtk::Align::Center);
    face.set_can_target(false);
    overlay.add_overlay(&face);
    overlay.upcast()
}

fn rounded_rect(cairo: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0);
    cairo.new_sub_path();
    cairo.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cairo.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cairo.arc(
        x + r,
        y + h - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cairo.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cairo.close_path();
}

pub fn guild_avatar_widget(guild: &Guild, size: i32) -> gtk::Widget {
    // AspectFrame 1:1 + obey_child=false ignores the image's natural aspect so
    // every logo stays a hard square. Never stack emoji under icon_url — logos
    // are often transparent and show as two overlapping graphics.
    let frame = gtk::AspectFrame::new(0.5, 0.5, 1.0, false);
    frame.set_obey_child(false);
    frame.add_css_class("dn-guild-avatar");
    frame.set_overflow(gtk::Overflow::Hidden);
    frame.set_size_request(size, size);
    frame.set_hexpand(false);
    frame.set_vexpand(false);
    frame.set_halign(gtk::Align::Center);
    frame.set_valign(gtk::Align::Center);
    if let Some(url) = guild.icon_url.as_deref().filter(|u| !u.is_empty()) {
        let picture = gtk::Picture::new();
        picture.add_css_class("dn-guild-icon");
        picture.set_content_fit(gtk::ContentFit::Cover);
        picture.set_can_shrink(true);
        picture.set_halign(gtk::Align::Fill);
        picture.set_valign(gtk::Align::Fill);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        images::bind_picture(&picture, Some(url));
        let mapped = url.to_owned();
        picture.connect_map(move |picture| images::reapply_picture(picture, &mapped));
        frame.set_child(Some(&picture));
        return frame.upcast();
    }
    let fallback = if let Some(emoji) = guild.emoji.as_deref().filter(|e| !e.is_empty()) {
        let label = gtk::Label::new(Some(emoji));
        label.add_css_class("dn-guild-emoji");
        label.set_halign(gtk::Align::Center);
        label.set_valign(gtk::Align::Center);
        label.upcast::<gtk::Widget>()
    } else {
        let initial = guild
            .name
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "#".into());
        let label = gtk::Label::new(Some(&initial));
        label.add_css_class("dn-guild-initial");
        label.set_halign(gtk::Align::Center);
        label.set_valign(gtk::Align::Center);
        label.upcast()
    };
    frame.set_child(Some(&fallback));
    frame.upcast()
}

pub fn fill_joined_guilds_nav(
    box_: &gtk::Box,
    guilds: &[JoinedGuild],
    active_handle: Option<&str>,
    collapsed: bool,
    sender: Sender<AppMsg>,
) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
    if guilds.is_empty() {
        box_.set_visible(false);
        return;
    }
    box_.set_visible(true);
    let heading = gtk::Label::new(Some("Your guilds"));
    heading.add_css_class("dn-nav-guilds-heading");
    heading.set_xalign(0.0);
    heading.set_visible(!collapsed);
    box_.append(&heading);
    for guild in guilds {
        let active = active_handle.is_some_and(|handle| handle.eq_ignore_ascii_case(&guild.handle));
        box_.append(&joined_guild_nav_btn(
            guild,
            active,
            collapsed,
            sender.clone(),
        ));
    }
}

fn joined_guild_nav_btn(
    guild: &JoinedGuild,
    active: bool,
    collapsed: bool,
    sender: Sender<AppMsg>,
) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-nav-btn");
    btn.add_css_class("dn-nav-guild");
    if active {
        btn.add_css_class("active");
    }
    btn.set_halign(if collapsed {
        gtk::Align::Center
    } else {
        gtk::Align::Fill
    });
    let missed = if active { 0 } else { guild.missed_commits };
    let tip = if missed > 0 {
        let unit = if missed == 1 { "commit" } else { "commits" };
        format!(
            "{}, {} missed {}",
            guild.name,
            if missed > 99 {
                "99+".into()
            } else {
                missed.to_string()
            },
            unit
        )
    } else {
        guild.name.clone()
    };
    btn.set_tooltip_text(Some(&tip));
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let icon = gtk::Overlay::new();
    icon.add_css_class("dn-nav-guild-icon");
    icon.set_size_request(16, 16);
    icon.set_hexpand(false);
    icon.set_vexpand(false);
    icon.set_halign(gtk::Align::Center);
    icon.set_valign(gtk::Align::Center);
    icon.set_child(Some(&guild_avatar_widget(&guild.as_guild(), 16)));
    if collapsed && missed > 0 {
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("dn-nav-guild-dot");
        dot.set_halign(gtk::Align::End);
        dot.set_valign(gtk::Align::Start);
        dot.set_can_target(false);
        icon.add_overlay(&dot);
    }
    row.append(&icon);
    let name = gtk::Label::new(Some(&guild.name));
    name.set_xalign(0.0);
    name.set_hexpand(true);
    name.set_ellipsize(pango::EllipsizeMode::End);
    name.set_visible(!collapsed);
    if missed > 0 {
        name.add_css_class("dn-nav-guild-unread");
    }
    row.append(&name);
    if !collapsed {
        if let Some(label) = guild.missed_label().filter(|_| missed > 0) {
            let count = gtk::Label::new(Some(&label));
            count.add_css_class("dn-nav-guild-missed");
            count.set_halign(gtk::Align::End);
            count.set_valign(gtk::Align::Center);
            row.append(&count);
        }
    }
    btn.set_child(Some(&row));
    let handle = guild.handle.clone();
    btn.connect_clicked(move |_| sender.emit(AppMsg::OpenGuild(handle.clone())));
    pointer(&btn);
    btn
}

pub fn fill_guilds_directory(
    list: &gtk::ListBox,
    guilds: &[Guild],
    unavailable: bool,
    query: &str,
    sender: Sender<AppMsg>,
) {
    clear_list(list);
    if unavailable {
        list.append(&empty_row(
            "fatal: guilds unavailable",
            "Guilds aren’t available on this account yet.",
        ));
        return;
    }
    if guilds.is_empty() {
        let detail = if query.trim().is_empty() {
            "When guilds are listed, they show up here."
        } else {
            "No guilds matched that search."
        };
        list.append(&empty_row("fatal: no guilds", detail));
        return;
    }
    for (index, guild) in guilds.iter().enumerate() {
        list.append(&guild_directory_row(guild, sender.clone()));
        if index % 6 == 5 {
            pump_ui();
        }
    }
}

fn guild_directory_row(guild: &Guild, sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(true);
    row.add_css_class("dn-guild-row");
    let wrap = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    wrap.set_margin_top(8);
    wrap.set_margin_bottom(8);
    wrap.set_margin_start(12);
    wrap.set_margin_end(12);
    wrap.append(&guild_avatar_widget(guild, 32));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.set_hexpand(true);
    let name = gtk::Label::new(Some(&guild.name));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    col.append(&name);
    let handle = gtk::Label::new(Some(&format!("#{}", guild.handle)));
    handle.add_css_class("dn-handle");
    handle.set_xalign(0.0);
    col.append(&handle);
    if let Some(description) = guild
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let blurb = gtk::Label::new(Some(description));
        blurb.add_css_class("dn-muted");
        blurb.set_xalign(0.0);
        blurb.set_ellipsize(pango::EllipsizeMode::End);
        blurb.set_max_width_chars(48);
        col.append(&blurb);
    }
    wrap.append(&col);
    let meta = gtk::Box::new(gtk::Orientation::Vertical, 4);
    meta.set_halign(gtk::Align::End);
    meta.set_valign(gtk::Align::Center);
    let members = gtk::Label::new(Some(&if guild.member_count == 1 {
        "1 member".into()
    } else {
        format!("{} members", guild.member_count)
    }));
    members.add_css_class("dn-mono");
    members.add_css_class("dn-muted");
    members.set_xalign(1.0);
    meta.append(&members);
    let chips = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    chips.set_halign(gtk::Align::End);
    if guild.is_joined {
        chips.append(&guild_chip("Joined"));
    }
    if guild.is_muted {
        chips.append(&guild_chip("Muted"));
    }
    if guild.is_paused {
        chips.append(&guild_chip("Paused"));
    }
    if chips.first_child().is_some() {
        meta.append(&chips);
    }
    wrap.append(&meta);
    row.set_child(Some(&wrap));
    let handle = guild.handle.clone();
    row.connect_activate(move |_| sender.emit(AppMsg::OpenGuild(handle.clone())));
    row
}

fn guild_chip(label: &str) -> gtk::Label {
    let chip = gtk::Label::new(Some(label));
    chip.add_css_class("dn-profile-chip");
    chip
}

pub fn fill_guild_hero(
    hero: &gtk::Box,
    guild: &Guild,
    can_moderate: bool,
    moderator: Option<&User>,
    sender: Sender<AppMsg>,
) {
    while let Some(child) = hero.first_child() {
        hero.remove(&child);
    }
    hero.add_css_class("dn-profile-hero");
    hero.add_css_class("dn-guild-hero");
    hero.set_hexpand(true);
    let header = gtk::Box::new(gtk::Orientation::Vertical, 10);
    header.add_css_class("dn-profile-header");
    header.set_margin_top(12);
    header.set_margin_bottom(12);
    header.set_margin_start(16);
    header.set_margin_end(16);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    top.append(&guild_avatar_widget(guild, 56));
    let titles = gtk::Box::new(gtk::Orientation::Vertical, 4);
    titles.set_hexpand(true);
    let name = gtk::Label::new(Some(&guild.name));
    name.add_css_class("dn-title");
    name.set_xalign(0.0);
    titles.append(&name);
    let handle = gtk::Label::new(Some(&format!("#{}", guild.handle)));
    handle.add_css_class("dn-handle");
    handle.set_xalign(0.0);
    titles.append(&handle);
    top.append(&titles);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_valign(gtk::Align::Start);
    let handle_key = guild.handle.clone();
    if guild.is_joined {
        let leave = action_button(None, "Leave", false, {
            let sender = sender.clone();
            let handle = handle_key.clone();
            move || sender.emit(AppMsg::LeaveGuild(handle.clone()))
        });
        actions.append(&leave);
        let mute = action_button(
            None,
            if guild.is_muted { "Unmute" } else { "Mute" },
            false,
            {
                let sender = sender.clone();
                let handle = handle_key.clone();
                let muted = guild.is_muted;
                move || {
                    if muted {
                        sender.emit(AppMsg::UnmuteGuild(handle.clone()));
                    } else {
                        sender.emit(AppMsg::MuteGuild(handle.clone()));
                    }
                }
            },
        );
        actions.append(&mute);
    } else {
        let join = action_button(None, "Join", true, {
            let sender = sender.clone();
            let handle = handle_key.clone();
            move || sender.emit(AppMsg::JoinGuild(handle.clone()))
        });
        actions.append(&join);
    }
    if guild.is_joined && !guild.is_paused {
        let post = action_button(None, "Post", true, {
            let sender = sender.clone();
            let handle = handle_key.clone();
            move || sender.emit(AppMsg::ComposeGuildPost(handle.clone()))
        });
        actions.append(&post);
    }
    let members_btn = action_button(None, "Members", false, {
        let sender = sender.clone();
        let handle = handle_key.clone();
        move || sender.emit(AppMsg::OpenGuildMembers(handle.clone()))
    });
    actions.append(&members_btn);
    if can_moderate {
        let edit = action_button(None, "Edit", false, {
            let sender = sender.clone();
            let handle = handle_key.clone();
            move || sender.emit(AppMsg::EditGuild(handle.clone()))
        });
        actions.append(&edit);
    }
    let more = gtk::MenuButton::new();
    more.add_css_class("flat");
    more.add_css_class("dn-icon-btn");
    more.set_icon_name("dn-ellipsis-symbolic");
    more.set_tooltip_text(Some("More"));
    more.set_always_show_arrow(false);
    pointer(&more);
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list.set_margin_top(4);
    list.set_margin_bottom(4);
    list.set_margin_start(4);
    list.set_margin_end(4);
    list.set_size_request(180, -1);
    list.append(&user_menu_item(
        "dn-flag-symbolic",
        "Report guild",
        {
            let sender = sender.clone();
            let handle = handle_key.clone();
            let name = guild.name.clone();
            move || {
                sender.emit(AppMsg::ReportGuild {
                    handle: handle.clone(),
                    name: name.clone(),
                })
            }
        },
        &popover,
    ));
    popover.set_child(Some(&list));
    more.set_popover(Some(&popover));
    actions.append(&more);
    top.append(&actions);
    header.append(&top);
    if let Some(description) = guild
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let blurb = gtk::Label::new(Some(description));
        blurb.set_wrap(true);
        blurb.set_xalign(0.0);
        header.append(&blurb);
    }
    if let Some(moderator) = moderator.filter(|user| !user.username.trim().is_empty()) {
        header.append(&guild_moderator_line(moderator, sender.clone()));
    }
    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let members = gtk::Label::new(Some(&if guild.member_count == 1 {
        "1 member".into()
    } else {
        format!("{} members", guild.member_count)
    }));
    members.add_css_class("dn-mono");
    members.add_css_class("dn-muted");
    meta.append(&members);
    if guild.is_joined {
        meta.append(&guild_chip("Joined"));
    }
    if guild.is_muted {
        meta.append(&guild_chip("Muted"));
    }
    if guild.is_paused {
        meta.append(&guild_chip("Paused"));
    }
    header.append(&meta);
    hero.append(&header);
}

fn guild_moderator_line(moderator: &User, sender: Sender<AppMsg>) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_valign(gtk::Align::Center);
    let label = gtk::Label::new(Some("Moderators"));
    label.add_css_class("dn-muted");
    row.append(&label);
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-text-btn");
    pointer(&btn);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    inner.append(&avatar_widget(Some(moderator), 20, false));
    let handle = gtk::Label::new(Some(&format!("@{}", moderator.username)));
    handle.add_css_class("dn-handle");
    inner.append(&handle);
    btn.set_child(Some(&inner));
    btn.set_tooltip_text(Some(moderator.display_name()));
    let username = moderator.username.clone();
    btn.connect_clicked(move |_| {
        sender.emit(AppMsg::OpenProfile(username.clone()));
    });
    row.append(&btn);
    row
}

fn quoted_commit_widget(quoted: Option<&Commit>, sender: Sender<AppMsg>) -> gtk::Widget {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
    card.add_css_class("dn-quote");
    match quoted.filter(|c| !c.is_deleted()) {
        None => {
            let label = gtk::Label::new(Some(if quoted.is_none() {
                "[unavailable]  This commit isn't available."
            } else {
                "[deleted]  This commit was deleted."
            }));
            label.add_css_class("dn-muted");
            label.add_css_class("dn-mono");
            label.set_xalign(0.0);
            card.append(&label);
        }
        Some(commit) => {
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            if let Some(author) = &commit.author {
                head.append(&author_avatar_widget(Some(author), 20, false));
                let name = gtk::Label::new(Some(author.display_name()));
                name.add_css_class("dn-name");
                head.append(&name);
                let handle = gtk::Label::new(Some(&format!("@{}", author.username)));
                handle.add_css_class("dn-handle");
                head.append(&handle);
            }
            card.append(&head);
            if let Some(body) = &commit.body {
                card.append(&body::clamped_body_widget(
                    body,
                    "dn-body",
                    body::CapturedMentions::from_commit(commit),
                    Some(&sender),
                    150,
                    false,
                ));
            }
            if !commit.images.is_empty() {
                card.append(&commit_gallery(&commit.images));
            }
            if let Some(poll) = &commit.poll {
                card.append(&commit_poll_widget(
                    commit,
                    poll,
                    None,
                    &[],
                    sender.clone(),
                    true,
                ));
            }
            if let Some(preview) = &commit.link_preview {
                card.append(&link_preview_widget(
                    preview,
                    Some(commit.id.as_str()),
                    sender.clone(),
                ));
            }
            let id = commit.id.clone();
            let click = gtk::GestureClick::new();
            click.connect_released(move |_, _, _, _| {
                sender.emit(AppMsg::OpenCommit(id.clone()));
            });
            card.add_controller(click);
            pointer(&card);
        }
    }
    card.upcast()
}

fn commit_poll_widget(
    commit: &Commit,
    poll: &Poll,
    me_id: Option<&str>,
    org_ids: &[String],
    sender: Sender<AppMsg>,
    is_static: bool,
) -> gtk::Widget {
    let now = Utc::now();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.add_css_class("dn-poll");
    root.set_hexpand(true);
    let claim = gtk::GestureClick::new();
    claim.set_button(1);
    claim.set_propagation_phase(gtk::PropagationPhase::Capture);
    claim.connect_pressed(|gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
    });
    root.add_controller(claim);

    let can_vote =
        !is_static && poll.can_vote(me_id, commit) && !commit.is_owned_by(me_id, org_ids);
    if poll.shows_results() {
        for option in &poll.options {
            root.append(&poll_result_row(option));
        }
        let summary = gtk::Label::new(Some(&poll.summary(now)));
        summary.add_css_class("dn-poll-summary");
        summary.add_css_class("dn-mono");
        summary.add_css_class("dn-muted");
        summary.set_xalign(0.0);
        root.append(&summary);
    } else if can_vote {
        let selected = Rc::new(RefCell::new(None::<String>));
        let mut group: Option<gtk::CheckButton> = None;
        for option in &poll.options {
            let radio = gtk::CheckButton::with_label(&option.label);
            radio.add_css_class("dn-poll-choice");
            if let Some(first) = &group {
                radio.set_group(Some(first));
            } else {
                group = Some(radio.clone());
            }
            let id = option.id.clone();
            let selected = selected.clone();
            radio.connect_toggled(move |radio| {
                if radio.is_active() {
                    *selected.borrow_mut() = Some(id.clone());
                }
            });
            root.append(&radio);
        }
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let status = gtk::Label::new(Some(&poll.status(now)));
        status.add_css_class("dn-poll-summary");
        status.add_css_class("dn-mono");
        status.add_css_class("dn-muted");
        status.set_xalign(0.0);
        status.set_hexpand(true);
        footer.append(&status);
        let vote = gtk::Button::with_label("Vote");
        vote.add_css_class("suggested-action");
        pointer(&vote);
        let commit_id = commit.id.clone();
        vote.connect_clicked(move |_| {
            if let Some(option) = selected.borrow().clone() {
                sender.emit(AppMsg::VotePoll {
                    commit: commit_id.clone(),
                    option,
                });
            }
        });
        footer.append(&vote);
        root.append(&footer);
    } else {
        for option in &poll.options {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.add_css_class("dn-poll-option");
            let label = gtk::Label::new(Some(&option.label));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            row.append(&label);
            root.append(&row);
        }
        let status = gtk::Label::new(Some(&poll.status(now)));
        status.add_css_class("dn-poll-summary");
        status.add_css_class("dn-mono");
        status.add_css_class("dn-muted");
        status.set_xalign(0.0);
        root.append(&status);
    }
    root.upcast()
}

fn poll_result_row(option: &devnull_api::PollOption) -> gtk::Widget {
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-poll-option");
    overlay.set_overflow(gtk::Overflow::Hidden);
    let share = option.share();
    let voted = option.voted;
    let bar = gtk::DrawingArea::new();
    bar.set_hexpand(true);
    bar.set_content_height(36);
    let dark = adw_is_dark();
    bar.set_draw_func(move |_, cr, width, height| {
        let fraction = (share as f64 / 100.0).clamp(0.0, 1.0);
        let (r, g, b) = if voted {
            if dark {
                (0.23, 0.35, 0.62)
            } else {
                (0.91, 0.94, 0.99)
            }
        } else {
            wash_rgb(dark)
        };
        cr.set_source_rgb(r, g, b);
        cr.rectangle(0.0, 0.0, f64::from(width) * fraction, f64::from(height));
        let _ = cr.fill();
    });
    overlay.set_child(Some(&bar));
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_start(12);
    row.set_margin_end(12);
    row.set_margin_top(8);
    row.set_margin_bottom(8);
    let label = gtk::Label::new(Some(&option.label));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    if voted {
        label.add_css_class("dn-poll-voted-label");
    }
    row.append(&label);
    if voted {
        row.append(&named_icon("dn-check-symbolic", 16));
    }
    let pct = gtk::Label::new(Some(&format!("{share}%")));
    pct.add_css_class("dn-mono");
    row.append(&pct);
    overlay.add_overlay(&row);
    overlay.upcast()
}

pub fn day_marker(
    label: &str,
    previous_lane: Option<&str>,
    connected: bool,
    dashed: bool,
) -> gtk::ListBoxRow {
    feed_separator(label, previous_lane, false, connected, dashed)
}

pub fn last_visit_marker(
    previous_lane: Option<&str>,
    connected: bool,
    dashed: bool,
) -> gtk::ListBoxRow {
    feed_separator("HEAD@{last visit}", previous_lane, true, connected, dashed)
}

fn feed_separator(
    label: &str,
    previous_lane: Option<&str>,
    last_visit: bool,
    connected: bool,
    dashed: bool,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-commit-row");
    row.set_overflow(gtk::Overflow::Visible);
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let marker_rail = rail(
        previous_lane.unwrap_or("#d3d7dd"),
        previous_lane,
        if dashed {
            RailKind::Dashed
        } else if connected && previous_lane.is_some() {
            RailKind::Segment
        } else {
            RailKind::Day
        },
    );
    if last_visit {
        marker_rail.set_content_height(1);
    }
    outer.append(&marker_rail);
    let line = gtk::Box::new(
        gtk::Orientation::Horizontal,
        if last_visit { 12 } else { 8 },
    );
    line.add_css_class("dn-day");
    if last_visit {
        line.add_css_class("dn-last-visit");
    }
    line.set_hexpand(true);
    let text = gtk::Label::new(Some(label));
    text.add_css_class("dn-mono");
    text.add_css_class("dn-muted");
    ellipsize_label(&text);
    line.append(&text);
    if last_visit {
        line.append(&last_visit_rule());
    }
    outer.append(&line);
    row.set_child(Some(&outer));
    row
}

fn last_visit_rule() -> gtk::DrawingArea {
    let dash = gtk::DrawingArea::new();
    dash.add_css_class("dn-last-visit-rule");
    dash.set_hexpand(true);
    dash.set_vexpand(false);
    dash.set_halign(gtk::Align::Fill);
    dash.set_valign(gtk::Align::Center);
    dash.set_content_height(1);
    dash.set_size_request(-1, 1);
    let (r, g, b) = if adw_is_dark() {
        rgb("#2a2a2d")
    } else {
        rgb("#e1e4e8")
    };
    dash.set_draw_func(move |_, cairo, width, height| {
        let y = f64::from(height).max(1.0) / 2.0;
        cairo.set_line_width(1.0);
        cairo.set_dash(&[4.0, 4.0], 0.0);
        cairo.set_source_rgb(r, g, b);
        cairo.move_to(0.0, y);
        cairo.line_to(f64::from(width), y);
        cairo.stroke().ok();
    });
    dash
}

pub fn last_visit_id(
    commits: &[Commit],
    last_visit: Option<&str>,
    me_id: Option<&str>,
) -> Option<String> {
    let stamp = last_visit?;
    let seen_at = DateTime::parse_from_rfc3339(stamp)
        .ok()?
        .with_timezone(&Utc);
    let first_seen = commits
        .iter()
        .position(|commit| commit.created_at.is_some_and(|created| created <= seen_at))?;
    commits[..first_seen]
        .iter()
        .any(|commit| commit.author_id() != me_id)
        .then(|| commits[first_seen].id.clone())
}

pub fn paint_new_posts(button: &gtk::Button, count: u32, authors: &[User], away: bool) {
    button.set_visible(count > 0 && away);
    if count == 0 {
        button.set_child(None::<&gtk::Widget>);
        return;
    }
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_valign(gtk::Align::Center);
    row.append(&named_icon("dn-arrow-up-symbolic", 16));
    if !authors.is_empty() {
        let stack = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        stack.add_css_class("dn-new-posts-avatars");
        for (index, author) in authors.iter().take(3).enumerate() {
            let avatar = author_avatar_widget(Some(author), 22, false);
            avatar.add_css_class("dn-new-posts-avatar");
            if index > 0 {
                avatar.set_margin_start(-8);
            }
            stack.append(&avatar);
        }
        row.append(&stack);
    }
    row.append(&gtk::Label::new(Some("New commits")));
    button.set_child(Some(&row));
    button.set_tooltip_text(Some("Jump to newest"));
}

pub fn root_row(detail: &str) -> gtk::ListBoxRow {
    history_end_row(detail, false)
}

fn history_end_row(detail: &str, incoming: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let gray = if adw_is_dark() { "#36363a" } else { "#d3d7dd" };
    outer.append(&rail(gray, incoming.then_some(gray), RailKind::Root));
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 4);
    box_.add_css_class("dn-root");
    box_.set_hexpand(true);
    let label = gtk::Label::new(Some(detail));
    label.add_css_class("dn-muted");
    shrink_label(&label);
    box_.append(&label);
    outer.append(&box_);
    row.set_child(Some(&outer));
    row
}

pub fn notification_empty(
    fatal: &str,
    detail: &str,
    show_all: bool,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = empty_row(fatal, detail);
    if !show_all {
        return row;
    }
    let Some(child) = row.child() else {
        return row;
    };
    let Ok(box_) = child.downcast::<gtk::Box>() else {
        return row;
    };
    let btn = gtk::Button::with_label("Show all notifications");
    btn.add_css_class("flat");
    btn.add_css_class("dn-filter-show-all");
    btn.set_halign(gtk::Align::Center);
    pointer(&btn);
    btn.connect_clicked(move |_| sender.emit(AppMsg::ShowAllNotificationFilters));
    box_.append(&btn);
    row
}

pub fn empty_row(fatal: &str, detail: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_margin_top(32);
    box_.set_margin_bottom(32);
    box_.set_margin_start(24);
    box_.set_margin_end(24);
    box_.set_halign(gtk::Align::Center);
    let f = gtk::Label::new(Some(fatal));
    f.add_css_class("dn-fatal");
    shrink_label(&f);
    f.set_justify(gtk::Justification::Center);
    f.set_xalign(0.5);
    box_.append(&f);
    let d = gtk::Label::new(Some(detail));
    d.add_css_class("dn-muted");
    shrink_label(&d);
    d.set_justify(gtk::Justification::Center);
    d.set_xalign(0.5);
    d.set_max_width_chars(40);
    box_.append(&d);
    row.set_child(Some(&box_));
    row
}

const GITHUB_README_HOWTO: &str = "https://docs.github.com/en/account-and-profile/setting-up-and-managing-your-github-profile/customizing-your-profile/managing-your-profile-readme";

pub fn profile_readme_row(
    result: &Result<Option<String>, ApiError>,
    handle: &str,
    github_login: &str,
    own: bool,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    match result {
        Err(_) => readme_empty(
            "fatal: unable to access 'https://github.com/'",
            "GitHub didn't answer. Try again in a few minutes.",
            None,
            sender,
        ),
        Ok(None) => {
            let detail = if own {
                format!(
                    "Add a README.md to a GitHub repository named {github_login}, and it shows up here."
                )
            } else {
                format!("@{handle} doesn't have a profile README on GitHub.")
            };
            readme_empty(
                "fatal: README.md: No such file or directory",
                &detail,
                own.then_some(("How to", GITHUB_README_HOWTO)),
                sender,
            )
        }
        Ok(Some(source)) => readme_content(source, github_login, sender),
    }
}

fn readme_empty(
    fatal: &str,
    detail: &str,
    extra: Option<(&str, &str)>,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_margin_top(32);
    box_.set_margin_bottom(32);
    box_.set_margin_start(24);
    box_.set_margin_end(24);
    box_.set_halign(gtk::Align::Center);
    let f = gtk::Label::new(Some(fatal));
    f.add_css_class("dn-fatal");
    f.set_wrap(true);
    f.set_justify(gtk::Justification::Center);
    box_.append(&f);
    let d = gtk::Label::new(Some(detail));
    d.add_css_class("dn-muted");
    d.set_wrap(true);
    d.set_max_width_chars(48);
    d.set_justify(gtk::Justification::Center);
    box_.append(&d);
    if let Some((label, url)) = extra {
        let link = gtk::Button::with_label(label);
        link.add_css_class("flat");
        link.add_css_class("dn-profile-link");
        pointer(&link);
        let url = url.to_owned();
        link.connect_clicked(move |_| sender.emit(AppMsg::OpenWeb(url.clone())));
        box_.append(&link);
    }
    row.set_child(Some(&box_));
    row
}

fn readme_content(source: &str, github_login: &str, sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 12);
    wrap.add_css_class("dn-readme");
    wrap.set_hexpand(true);
    let markdown = readme_markdown(source);
    for part in readme_parts(&markdown, github_login) {
        match part {
            ReadmePart::Markdown(text) => {
                if text.trim().is_empty() {
                    continue;
                }
                let body = body::body_widget(
                    &text,
                    "dn-readme-body",
                    body::CapturedMentions::default(),
                    Some(&sender),
                    false,
                );
                wrap.append(&body);
            }
            ReadmePart::Image { url, alt } => {
                wrap.append(&readme_image(&url, &alt, &sender));
            }
        }
    }
    let source_url = format!("https://github.com/{github_login}/{github_login}");
    let source_btn = gtk::Button::with_label(&format!("{github_login}/README.md on GitHub"));
    source_btn.add_css_class("flat");
    source_btn.add_css_class("dn-readme-source");
    source_btn.set_halign(gtk::Align::Start);
    pointer(&source_btn);
    source_btn.connect_clicked(move |_| sender.emit(AppMsg::OpenWeb(source_url.clone())));
    wrap.append(&source_btn);
    row.set_child(Some(&wrap));
    row
}

fn readme_image(url: &str, alt: &str, sender: &Sender<AppMsg>) -> gtk::Widget {
    let pic = gtk::Picture::new();
    pic.add_css_class("dn-readme-image");
    pic.set_content_fit(gtk::ContentFit::Contain);
    pic.set_hexpand(true);
    pic.set_can_shrink(true);
    if !alt.is_empty() {
        pic.set_tooltip_text(Some(alt));
    }
    images::bind_picture(&pic, Some(url));
    open_on_click(&pic, Some(url), sender);
    pic.upcast()
}

#[derive(Debug, PartialEq, Eq)]
enum ReadmePart {
    Markdown(String),
    Image { url: String, alt: String },
}

fn readme_markdown(source: &str) -> String {
    let trimmed = source.trim();
    if trimmed.starts_with('<') {
        htmlish_to_markdown(trimmed)
    } else {
        trimmed.to_owned()
    }
}

fn htmlish_to_markdown(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find('>') else {
            out.push_str(after);
            break;
        };
        let tag = &after[..=end];
        let lower = tag.to_ascii_lowercase();
        if lower.starts_with("<img") {
            if let Some(src) = html_attr(tag, "src") {
                let alt = html_attr(tag, "alt").unwrap_or_default();
                out.push_str(&format!("![{alt}]({src})"));
            }
        } else if lower.starts_with("<br") {
            out.push('\n');
        } else if lower.starts_with("<hr") {
            out.push_str("\n\n---\n\n");
        } else if lower.starts_with("</p")
            || lower.starts_with("</div")
            || lower.starts_with("</h")
            || lower.starts_with("</li")
            || lower.starts_with("</tr")
        {
            out.push('\n');
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn html_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let i = lower.find(&needle)?;
    let rest = tag[i + needle.len()..].trim_start();
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let rest = &rest[1..];
        let end = rest.find(quote)?;
        Some(rest[..end].to_owned())
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(rest[..end].to_owned())
    }
}

fn github_asset_url(login: &str, src: &str) -> String {
    let src = src.trim();
    if src.starts_with("https://") || src.starts_with("http://") || src.starts_with("data:") {
        return src.to_owned();
    }
    let path = src.trim_start_matches("./").trim_start_matches('/');
    format!("https://raw.githubusercontent.com/{login}/{login}/HEAD/{path}")
}

fn readme_parts(markdown: &str, login: &str) -> Vec<ReadmePart> {
    let mut parts = Vec::new();
    let mut rest = markdown;
    loop {
        let md_at = rest.find("![");
        let html_at = rest
            .to_ascii_lowercase()
            .find("<img")
            .and_then(|i| rest.get(i..).map(|_| i));
        match (md_at, html_at) {
            (None, None) => {
                if !rest.is_empty() {
                    parts.push(ReadmePart::Markdown(rest.to_owned()));
                }
                break;
            }
            (Some(md), Some(html)) if html < md => {
                rest = take_html_image(rest, html, login, &mut parts);
            }
            (None, Some(html)) => {
                rest = take_html_image(rest, html, login, &mut parts);
            }
            (Some(md), _) => {
                rest = take_md_image(rest, md, login, &mut parts);
            }
        }
    }
    parts
}

fn take_md_image<'a>(
    rest: &'a str,
    at: usize,
    login: &str,
    parts: &mut Vec<ReadmePart>,
) -> &'a str {
    if at > 0 {
        parts.push(ReadmePart::Markdown(rest[..at].to_owned()));
    }
    let after = &rest[at + 2..];
    let Some(alt_end) = after.find("](") else {
        parts.push(ReadmePart::Markdown(rest[at..].to_owned()));
        return "";
    };
    let alt = after[..alt_end].to_owned();
    let url_part = &after[alt_end + 2..];
    let Some(url_end) = url_part.find(')') else {
        parts.push(ReadmePart::Markdown(rest[at..].to_owned()));
        return "";
    };
    let raw = url_part[..url_end].trim();
    let url = raw.split_whitespace().next().unwrap_or(raw);
    parts.push(ReadmePart::Image {
        url: github_asset_url(login, url),
        alt,
    });
    &url_part[url_end + 1..]
}

fn take_html_image<'a>(
    rest: &'a str,
    at: usize,
    login: &str,
    parts: &mut Vec<ReadmePart>,
) -> &'a str {
    if at > 0 {
        parts.push(ReadmePart::Markdown(rest[..at].to_owned()));
    }
    let after = &rest[at..];
    let Some(end) = after.find('>') else {
        parts.push(ReadmePart::Markdown(after.to_owned()));
        return "";
    };
    let tag = &after[..=end];
    if let Some(src) = html_attr(tag, "src") {
        parts.push(ReadmePart::Image {
            url: github_asset_url(login, &src),
            alt: html_attr(tag, "alt").unwrap_or_default(),
        });
    }
    &after[end + 1..]
}

pub fn append_notifications(
    list: &gtk::ListBox,
    items: &[Notification],
    groups: &HashMap<String, NotifGroup>,
    sender: Sender<AppMsg>,
) {
    let mut last_day = None;
    let mut previous = false;
    let mut prev_new = false;
    for item in items {
        if previous && prev_new && !item.is_unread() {
            list.append(&last_visit_marker(None, false, false));
        }
        if let Some(created) = item.created_at {
            let key = day_key(created);
            if last_day.as_ref() != Some(&key) {
                list.append(&day_marker(&day_label(created), None, false, false));
                last_day = Some(key);
            }
        }
        list.append(&notification_row(item, groups, sender.clone()));
        previous = true;
        prev_new = item.is_unread();
    }
    list.append(&history_end_row(
        "That's the oldest notification. There's nothing before it.",
        false,
    ));
}

fn notification_commit_id(item: &Notification) -> Option<String> {
    item.commit
        .as_ref()
        .map(|commit| commit.id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| item.subject_id.clone().filter(|id| !id.is_empty()))
}

#[derive(Clone)]
enum NotifGo {
    Commit(String),
    Profile(String),
    Organization(String),
}

fn notification_actor_go(item: &Notification) -> Option<NotifGo> {
    let user = item.actor.as_ref().or(item.actors.first())?;
    Some(if user.is_organization() {
        NotifGo::Organization(user.username.clone())
    } else {
        NotifGo::Profile(user.username.clone())
    })
}

/// Where the notification row itself goes — mirrors the web inbox links.
fn notification_go(item: &Notification) -> Option<NotifGo> {
    let kind = item.kind();
    if matches!(kind, "follow" | "followed" | "leveled_up") {
        return notification_actor_go(item);
    }
    if let Some(id) = notification_commit_id(item) {
        return Some(NotifGo::Commit(id));
    }
    notification_actor_go(item)
}

fn emit_notif_go(sender: &Sender<AppMsg>, go: NotifGo) {
    match go {
        NotifGo::Commit(id) => sender.emit(AppMsg::OpenCommit(id)),
        NotifGo::Profile(username) => sender.emit(AppMsg::OpenProfile(username)),
        NotifGo::Organization(handle) => sender.emit(AppMsg::OpenOrganization(handle)),
    }
}

fn bind_notification_open(widget: &impl WidgetExt, sender: Sender<AppMsg>, go: NotifGo) {
    pointer(widget);
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.connect_released(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        emit_notif_go(&sender, go.clone());
    });
    widget.add_controller(click);
}

fn notification_row(
    item: &Notification,
    groups: &HashMap<String, NotifGroup>,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("dn-commit-row");
    row.add_css_class("dn-commit");
    row.set_overflow(gtk::Overflow::Visible);
    let kind = item.kind();
    let go = notification_go(item);
    row.set_activatable(go.is_some());
    if go.is_some() {
        pointer(&row);
    }
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer.set_hexpand(true);
    outer.append(&notification_rail(item, sender.clone()));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
    content.add_css_class("dn-commit-content");
    content.set_hexpand(true);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.set_hexpand(true);
    header.set_valign(gtk::Align::Center);
    header.set_size_request(-1, 40);
    let moderation = matches!(kind, "approved" | "rejected" | "timed_out" | "timeout");
    if moderation {
        let chip = gtk::Label::new(Some(if matches!(kind, "timed_out" | "timeout") {
            "timeout"
        } else {
            kind
        }));
        chip.add_css_class("dn-mono");
        chip.add_css_class("dn-notif-chip");
        if matches!(kind, "rejected" | "timed_out" | "timeout") {
            chip.add_css_class("dn-over");
        } else {
            chip.add_css_class("dn-muted");
        }
        header.append(&chip);
    } else if let Some(chip_text) = item.level_chip() {
        let chip = gtk::Label::new(Some(&chip_text));
        chip.add_css_class("dn-mono");
        chip.add_css_class("dn-notif-chip");
        chip.add_css_class("dn-muted");
        header.append(&chip);
    } else {
        header.append(&notification_avatars(item, sender.clone()));
    }
    let time = gtk::Label::new(Some(&relative_time(item.created_at)));
    time.add_css_class("dn-muted");
    time.add_css_class("dn-mono");
    time.set_ellipsize(pango::EllipsizeMode::End);
    time.set_width_chars(1);
    time.set_hexpand(true);
    time.set_xalign(1.0);
    time.set_valign(gtk::Align::Center);
    header.append(&time);
    content.append(&header);

    let body = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    body.set_hexpand(true);
    body.set_valign(gtk::Align::Start);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 4);
    col.set_hexpand(true);
    col.append(&notification_headline_row(item, sender.clone()));
    if let Some(commit) = item.commit.as_ref() {
        if let Some(text) = commit.body.as_deref() {
            if !matches!(kind, "follow" | "followed") {
                let own = matches!(kind, "starred" | "star" | "approved" | "rejected");
                let excerpt = body::clamped_body_widget(
                    text,
                    "dn-body dn-muted",
                    body::CapturedMentions::from_commit(commit),
                    Some(&sender),
                    if own { 73 } else { 160 },
                    false,
                );
                if own {
                    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
                    card.add_css_class("dn-notif-excerpt");
                    card.append(&excerpt);
                    col.append(&card);
                } else {
                    col.append(&excerpt);
                }
            }
        }
    } else if kind == "leveled_up" {
        if let Some(description) = item
            .rank_description
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let excerpt = gtk::Label::new(Some(description));
            excerpt.add_css_class("dn-body");
            excerpt.add_css_class("dn-muted");
            excerpt.set_wrap(true);
            excerpt.set_wrap_mode(pango::WrapMode::WordChar);
            excerpt.set_xalign(0.0);
            shrink_label(&excerpt);
            col.append(&excerpt);
        }
    } else if matches!(kind, "timed_out" | "timeout") {
        if let Some(timeout) = &item.timeout {
            let mut lines = Vec::new();
            if let Some(duration) = timeout
                .duration
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                lines.push(format!("Duration: {duration}"));
            }
            if let Some(ends) = timeout.ends_at {
                lines.push(format!(
                    "Ends {}",
                    ends.with_timezone(&Local).format("%a, %d %b %Y %H:%M")
                ));
            }
            if !lines.is_empty() {
                let excerpt = gtk::Label::new(Some(&lines.join(" · ")));
                excerpt.add_css_class("dn-body");
                excerpt.add_css_class("dn-muted");
                excerpt.set_wrap(true);
                excerpt.set_wrap_mode(pango::WrapMode::WordChar);
                excerpt.set_xalign(0.0);
                shrink_label(&excerpt);
                col.append(&excerpt);
            }
        }
    }
    if item.is_grouped() {
        col.append(&notification_group_controls(item, groups, sender.clone()));
    }
    body.append(&col);
    if let Some(thumb) = notification_thumb(item, &sender) {
        body.append(&thumb);
    }
    content.append(&body);
    outer.append(&content);
    row.set_child(Some(&outer));
    bind_row_pointed(&row);
    if let Some(go) = go {
        let activate_sender = sender.clone();
        let activate_go = go.clone();
        row.connect_activate(move |_| {
            emit_notif_go(&activate_sender, activate_go.clone());
        });
        // ListBox activate is unreliable with SelectionMode::None; match Remotes inbox.
        let click = gtk::GestureClick::new();
        click.set_button(1);
        click.connect_released(move |_, _, _, _| {
            emit_notif_go(&sender, go.clone());
        });
        row.add_controller(click);
    }
    row
}

fn notification_lane_user(item: &Notification) -> Option<&User> {
    item.actor.as_ref().or(item.actors.first())
}

fn notification_rail(item: &Notification, sender: Sender<AppMsg>) -> gtk::Widget {
    let dark = adw_is_dark();
    let gray = if dark { "#36363a" } else { "#d3d7dd" };
    let actor = notification_lane_user(item);
    let kind = item.kind();
    let moderation = matches!(kind, "approved" | "rejected" | "timed_out" | "timeout");
    let avatar = matches!(kind, "reply" | "replied" | "mention" | "mentioned");
    let color = if moderation {
        gray.to_owned()
    } else {
        lane_color(actor, dark)
    };
    let variant = RailKind::Commit {
        incoming: false,
        terminator: true,
        dashed_in: false,
        reply_tail: false,
    };
    if avatar {
        return commit_rail(&color, None, variant, actor, false, sender);
    }
    let area = rail_area(&color, None, variant, true, false);
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-rail");
    overlay.set_hexpand(false);
    overlay.set_vexpand(true);
    overlay.set_overflow(gtk::Overflow::Visible);
    overlay.set_size_request(RAIL_WIDTH, -1);
    overlay.set_child(Some(&area));

    let node = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    node.add_css_class("dn-notif-node");
    node.set_halign(gtk::Align::Center);
    node.set_valign(gtk::Align::Start);
    node.set_margin_top(14);
    node.set_size_request(36, 36);
    let icon = named_icon(notification_icon(kind), 16);
    icon.set_halign(gtk::Align::Center);
    icon.set_valign(gtk::Align::Center);
    icon.set_hexpand(true);
    if moderation {
        icon.add_css_class("dn-muted");
    } else {
        let tone = hex_tone_class(&color);
        node.add_css_class(&tone);
        icon.add_css_class("dn-notif-icon");
        icon.add_css_class(&tone);
    }
    node.append(&icon);
    overlay.add_overlay(&node);
    overlay.upcast()
}

fn notification_icon(kind: &str) -> &'static str {
    match kind {
        "follow" | "followed" => "dn-user-plus-symbolic",
        "reply" | "replied" => "dn-message-square-reply-symbolic",
        "quote" | "quoted" => "dn-quote-symbolic",
        "star" | "starred" => "dn-star-filled-symbolic",
        "mention" | "mentioned" => "dn-at-sign-symbolic",
        "first_commit" => "dn-git-commit-vertical-symbolic",
        "leveled_up" => "dn-chevrons-up-symbolic",
        "approved" => "dn-check-symbolic",
        "rejected" => "dn-x-symbolic",
        "timed_out" | "timeout" => "dn-clock-3-symbolic",
        _ => "dn-bell-symbolic",
    }
}

fn others_and_action(others: i64, action: &str) -> String {
    let noun = if others == 1 { "other" } else { "others" };
    format!("and {others} {noun} {action}")
}

fn notification_and_rest(people: &[&User], others: i64, action: &str) -> String {
    if others == 1 {
        if let Some(second) = people.get(1) {
            return format!("and {} {action}", second.display_name());
        }
    }
    others_and_action(others, action)
}

fn notification_headline_row(item: &Notification, sender: Sender<AppMsg>) -> gtk::Widget {
    let kind = item.kind();
    if matches!(
        kind,
        "approved" | "rejected" | "leveled_up" | "timed_out" | "timeout"
    ) {
        let title = gtk::Label::new(Some(&item.action()));
        shrink_label(&title);
        return title.upcast();
    }
    let action = item.action();
    let actor = item.actor.as_ref().or(item.actors.first());
    let others = item.other_actors();
    let people = item.people();
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    line.set_hexpand(true);
    let identity = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    identity.set_valign(gtk::Align::Center);
    let name = gtk::Label::new(Some(actor.map(User::display_name).unwrap_or("someone")));
    name.add_css_class("dn-name");
    name.set_ellipsize(pango::EllipsizeMode::End);
    name.set_xalign(0.0);
    identity.append(&name);
    if others == 0 {
        if let Some(actor) = actor {
            let handle = gtk::Label::new(Some(&format!("@{}", actor.username)));
            handle.add_css_class("dn-handle");
            handle.set_ellipsize(pango::EllipsizeMode::End);
            handle.set_xalign(0.0);
            identity.append(&handle);
        }
    }
    if let Some(go) = notification_actor_go(item) {
        bind_notification_open(&identity, sender, go);
    }
    line.append(&identity);
    if others > 0 {
        let rest = gtk::Label::new(Some(&notification_and_rest(&people, others, &action)));
        rest.set_xalign(0.0);
        rest.set_wrap(true);
        rest.set_wrap_mode(pango::WrapMode::WordChar);
        rest.set_hexpand(true);
        line.append(&rest);
    } else {
        let verb = gtk::Label::new(Some(&action));
        verb.set_xalign(0.0);
        verb.set_wrap(true);
        verb.set_wrap_mode(pango::WrapMode::WordChar);
        verb.set_hexpand(true);
        line.append(&verb);
    }
    line.upcast()
}

fn notification_avatars(item: &Notification, sender: Sender<AppMsg>) -> gtk::Widget {
    let people = item.people();
    let shown: Vec<&User> = people.into_iter().take(3).collect();
    let extra = item.actors_total().saturating_sub(shown.len() as i64);
    let n = shown.len() as i32 + i32::from(extra > 0);
    if n <= 0 {
        return gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast();
    }
    let size = 32;
    let step = 24;
    let width = (n - 1) * step + size;
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-notif-avatars");
    overlay.set_halign(gtk::Align::Start);
    overlay.set_valign(gtk::Align::Center);
    overlay.set_overflow(gtk::Overflow::Visible);
    overlay.set_size_request(width, size);
    let measure = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    measure.set_size_request(width, size);
    overlay.set_child(Some(&measure));
    if extra > 0 {
        overlay.add_overlay(&notification_more_disc(
            extra,
            size,
            shown.len() as i32 * step,
        ));
    }
    for (index, actor) in shown.iter().enumerate().rev() {
        let btn = gtk::Button::new();
        btn.add_css_class("flat");
        btn.add_css_class("dn-rail-avatar");
        btn.set_has_frame(false);
        btn.set_can_focus(false);
        btn.set_halign(gtk::Align::Start);
        btn.set_valign(gtk::Align::Center);
        btn.set_margin_start(index as i32 * step);
        btn.set_child(Some(&author_avatar_widget(Some(actor), size, false)));
        pointer(&btn);
        let handle = actor.username.clone();
        let organization = actor.is_organization();
        let open = sender.clone();
        btn.connect_clicked(move |_| {
            emit_open_author_handle(&open, handle.clone(), organization);
        });
        overlay.add_overlay(&btn);
    }
    overlay.upcast()
}

fn notification_more_disc(extra: i64, size: i32, offset: i32) -> gtk::Widget {
    let disc = gtk::Overlay::new();
    disc.add_css_class("dn-notif-more");
    disc.set_halign(gtk::Align::Start);
    disc.set_valign(gtk::Align::Center);
    disc.set_hexpand(false);
    disc.set_vexpand(false);
    disc.set_overflow(gtk::Overflow::Hidden);
    disc.set_size_request(size, size);
    let measure = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    measure.set_size_request(size, size);
    disc.set_child(Some(&measure));
    let label = gtk::Label::new(Some(&format!("+{extra}")));
    label.add_css_class("dn-mono");
    label.add_css_class("dn-muted");
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(3);
    label.set_justify(gtk::Justification::Center);
    label.set_halign(gtk::Align::Center);
    label.set_valign(gtk::Align::Center);
    disc.add_overlay(&label);
    disc.set_margin_start(offset);
    disc.upcast()
}

fn notification_image_url(item: &Notification) -> Option<&str> {
    item.commit
        .as_ref()?
        .images
        .iter()
        .find_map(|image| image.url.as_deref().filter(|url| !url.is_empty()))
}

fn notification_thumb(item: &Notification, _sender: &Sender<AppMsg>) -> Option<gtk::Widget> {
    let url = notification_image_url(item)?;
    let wrap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    wrap.add_css_class("dn-notif-thumb");
    wrap.set_halign(gtk::Align::End);
    wrap.set_hexpand(false);
    wrap.set_overflow(gtk::Overflow::Hidden);
    wrap.set_size_request(40, 40);
    let pic = cover_picture();
    pic.set_hexpand(false);
    pic.set_vexpand(false);
    pic.set_size_request(40, 40);
    images::bind_picture(&pic, Some(url));
    if let Some(description) = item
        .commit
        .as_ref()
        .and_then(|commit| commit.images.first())
        .and_then(|image| image.description.as_deref())
        .filter(|value| !value.is_empty())
    {
        pic.set_tooltip_text(Some(description));
    }
    if let Some(commit) = item.commit.as_ref() {
        open_lightbox_on_click(&pic, Rc::new(lightbox_from_commit(&commit.images)), Some(0));
    }
    wrap.append(&pic);
    Some(wrap.upcast())
}

fn notification_group_controls(
    item: &Notification,
    groups: &HashMap<String, NotifGroup>,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let group = groups.get(&item.id);
    let open = group.is_some_and(|group| group.open);
    let noun = item.group_noun();
    let col = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let btn = gtk::Button::new();
    pointer(&btn);
    btn.add_css_class("flat");
    btn.add_css_class("dn-notif-group");
    btn.set_halign(gtk::Align::Start);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    inner.set_valign(gtk::Align::Center);
    inner.append(&named_icon("dn-chevron-right-symbolic", 14));
    let label = gtk::Label::new(Some(&if open {
        format!("Hide {noun}")
    } else {
        format!("{} {noun}", item.event_count.unwrap_or(1))
    }));
    inner.append(&label);
    btn.set_child(Some(&inner));
    let id = item.id.clone();
    btn.connect_clicked({
        let sender = sender.clone();
        move |_| sender.emit(AppMsg::ToggleNotificationGroup(id.clone()))
    });
    col.append(&btn);
    if open {
        col.append(&notification_group_body(item, group, sender));
    }
    col.upcast()
}

fn notification_group_body(
    item: &Notification,
    group: Option<&NotifGroup>,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list.add_css_class("dn-notif-group-list");
    list.set_margin_start(14);
    let noun = item.group_noun();
    let Some(group) = group else {
        return list.upcast();
    };
    for event in &group.items {
        list.append(&notification_event_line(event, sender.clone()));
    }
    if group.loading && group.items.is_empty() {
        list.append(&notification_event_skeleton());
        list.append(&notification_event_skeleton());
    }
    if group.failed {
        let fail = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        fail.set_margin_top(8);
        fail.set_margin_bottom(8);
        let copy = gtk::Label::new(Some(&format!("fatal: could not load {noun}")));
        copy.add_css_class("dn-mono");
        copy.add_css_class("dn-muted");
        fail.append(&copy);
        let retry = gtk::Button::with_label("Try again");
        pointer(&retry);
        retry.add_css_class("flat");
        let id = item.id.clone();
        retry.connect_clicked({
            let sender = sender.clone();
            move |_| sender.emit(AppMsg::LoadMoreNotificationGroup(id.clone()))
        });
        fail.append(&retry);
        list.append(&fail);
    }
    if !group.loading && !group.failed && group.cursor.is_some() {
        let more = gtk::Button::with_label(&format!("Show older {noun}"));
        pointer(&more);
        more.add_css_class("flat");
        more.add_css_class("dn-notif-group");
        more.set_halign(gtk::Align::Start);
        let id = item.id.clone();
        more.connect_clicked({
            let sender = sender.clone();
            move |_| sender.emit(AppMsg::LoadMoreNotificationGroup(id.clone()))
        });
        list.append(&more);
    }
    list.upcast()
}

fn notification_event_skeleton() -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_margin_top(8);
    row.set_margin_bottom(8);
    let avatar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    avatar.add_css_class("dn-skeleton-block");
    avatar.add_css_class("dn-skeleton-pulse");
    avatar.set_size_request(28, 28);
    row.append(&avatar);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    bar.add_css_class("dn-skeleton-block");
    bar.add_css_class("dn-skeleton-pulse");
    bar.set_hexpand(true);
    bar.set_size_request(-1, 12);
    bar.set_valign(gtk::Align::Center);
    row.append(&bar);
    row.upcast()
}

fn notification_event_line(item: &Notification, sender: Sender<AppMsg>) -> gtk::Widget {
    let kind = item.kind();
    let actor = notification_lane_user(item);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.add_css_class("dn-notif-event");
    row.set_hexpand(true);
    // Group event lines: stars/follows open the actor; otherwise the commit (web parity).
    let go = if matches!(
        kind,
        "star" | "starred" | "follow" | "followed" | "leveled_up"
    ) {
        notification_actor_go(item)
    } else {
        notification_go(item)
    };
    if let Some(go) = go {
        bind_notification_open(&row, sender.clone(), go);
    }
    if let Some(actor) = actor {
        let btn = gtk::Button::new();
        btn.add_css_class("flat");
        btn.add_css_class("dn-rail-avatar");
        btn.set_has_frame(false);
        btn.set_can_focus(false);
        btn.set_child(Some(&avatar_widget(Some(actor), 28, false)));
        pointer(&btn);
        let handle = actor.username.clone();
        let organization = actor.is_organization();
        let open = sender.clone();
        btn.connect_clicked(move |_| {
            emit_open_author_handle(&open, handle.clone(), organization);
        });
        row.append(&btn);
    } else {
        row.append(&avatar_widget(None, 28, false));
    }
    let who = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    who.set_hexpand(true);
    who.set_valign(gtk::Align::Center);
    let name = gtk::Label::new(Some(actor.map(User::display_name).unwrap_or("someone")));
    name.add_css_class("dn-name");
    name.set_ellipsize(pango::EllipsizeMode::End);
    name.set_xalign(0.0);
    who.append(&name);
    if let Some(actor) = actor {
        let handle = gtk::Label::new(Some(&format!("@{}", actor.username)));
        handle.add_css_class("dn-handle");
        handle.set_ellipsize(pango::EllipsizeMode::End);
        who.append(&handle);
    }
    if let Some(go) = notification_actor_go(item) {
        bind_notification_open(&who, sender, go);
    }
    row.append(&who);
    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    meta.set_valign(gtk::Align::Center);
    let icon = named_icon(notification_icon(kind), 16);
    if !matches!(kind, "approved" | "rejected" | "timed_out" | "timeout") {
        icon.add_css_class("dn-notif-icon");
        icon.add_css_class(&hex_tone_class(&lane_color(actor, adw_is_dark())));
    } else {
        icon.add_css_class("dn-muted");
    }
    meta.append(&icon);
    let time = gtk::Label::new(Some(&relative_time(item.created_at)));
    time.add_css_class("dn-muted");
    time.add_css_class("dn-mono");
    meta.append(&time);
    row.append(&meta);
    row.upcast()
}

pub fn inbox_row(
    item: &ConversationSummary,
    me: Option<&User>,
    active: Option<&ThreadRef>,
    compact: bool,
    pinned: bool,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("dn-inbox-row");
    if compact {
        row.add_css_class("compact");
    }
    let reference = ThreadRef::from_summary(item);
    if active == Some(&reference) {
        row.add_css_class("active");
    }
    row.set_activatable(true);
    pointer(&row);
    let me_id = me.map(|user| user.id.as_str());
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    box_.set_hexpand(true);
    let avatar_size = if compact { 32 } else { 40 };
    if item.is_org() {
        box_.append(&org_avatar_stack(&item.others(me_id), avatar_size));
    } else {
        box_.append(&avatar_widget(item.partner.as_ref(), avatar_size, true));
    }
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    let headline = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    headline.set_hexpand(true);
    let title = gtk::Label::new(Some(&item.title_for(me)));
    title.add_css_class("dn-name");
    title.set_tooltip_text(Some(&item.title_for(me)));
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.set_xalign(0.0);
    title.set_hexpand(false);
    title.set_width_chars(1);
    title.set_max_width_chars(24);
    headline.append(&title);
    let selected_org = item.is_org() && active == Some(&reference);
    if !selected_org {
        let meta = gtk::Label::new(Some(&item.handle_or_meta(me_id)));
        meta.add_css_class("dn-mono");
        meta.add_css_class("dn-muted");
        meta.add_css_class("dn-inbox-meta");
        meta.set_ellipsize(pango::EllipsizeMode::End);
        meta.set_hexpand(false);
        meta.set_xalign(0.0);
        headline.append(&meta);
    }
    text.append(&headline);
    let preview = gtk::Label::new(Some(&item.preview_for(me_id)));
    preview.add_css_class("dn-muted");
    preview.add_css_class("dn-inbox-preview");
    if item.ahead > 0 {
        preview.add_css_class("unread");
    }
    preview.set_tooltip_text(Some(&item.preview_for(me_id)));
    ellipsize_label(&preview);
    text.append(&preview);
    box_.append(&text);
    let trailing = gtk::Box::new(gtk::Orientation::Vertical, 0);
    trailing.set_valign(gtk::Align::Center);
    trailing.set_halign(gtk::Align::End);
    if pinned {
        let pin = named_icon("dn-pin-symbolic", 14);
        pin.add_css_class("dn-muted");
        pin.add_css_class("dn-inbox-pin");
        trailing.append(&pin);
    }
    if item.ahead > 0 {
        let badge = gtk::Label::new(Some(&format!("{} ahead", item.ahead)));
        badge.add_css_class("dn-ahead");
        trailing.append(&badge);
    } else {
        let time = relative_time(item.last_message_at);
        if !time.is_empty() {
            let stamp = gtk::Label::new(Some(&time));
            stamp.add_css_class("dn-mono");
            stamp.add_css_class("dn-muted");
            stamp.add_css_class("dn-inbox-time");
            trailing.append(&stamp);
        }
    }
    box_.append(&trailing);
    row.set_child(Some(&box_));
    open_thread_on_click(&row, sender, reference);
    row
}

fn org_avatar_stack(users: &[&User], size: i32) -> gtk::Widget {
    let wrap = gtk::Fixed::new();
    wrap.add_css_class("dn-org-avatar");
    wrap.set_size_request(size, size);
    wrap.set_overflow(gtk::Overflow::Visible);
    match users {
        [] => wrap.put(&round_stack_avatar(None, size), 0.0, 0.0),
        [only] => wrap.put(&round_stack_avatar(Some(only), size), 0.0, 0.0),
        [first, second, ..] => {
            let small = ((f64::from(size) * 0.7).round() as i32).max(18);
            let offset = f64::from(size - small);
            wrap.put(&round_stack_avatar(Some(first), small), 0.0, 0.0);
            let front = round_stack_avatar(Some(second), small);
            front.add_css_class("dn-org-avatar-front");
            wrap.put(&front, offset, offset);
        }
    }
    wrap.upcast()
}

fn round_stack_avatar(user: Option<&User>, size: i32) -> gtk::Widget {
    let clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    clip.add_css_class("dn-org-stack-item");
    clip.set_overflow(gtk::Overflow::Hidden);
    clip.set_halign(gtk::Align::Start);
    clip.set_valign(gtk::Align::Start);
    clip.set_size_request(size, size);
    let avatar = avatar_widget(user, size, false);
    avatar.set_overflow(gtk::Overflow::Hidden);
    clip.append(&avatar);
    clip.upcast()
}

pub fn inbox_people_row(user: &User, sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("dn-inbox-row");
    row.set_activatable(true);
    pointer(&row);
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    box_.append(&avatar_widget(Some(user), 36, true));
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let headline = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_ellipsize(pango::EllipsizeMode::End);
    name.set_xalign(0.0);
    name.set_hexpand(false);
    name.set_width_chars(1);
    name.set_max_width_chars(24);
    headline.append(&name);
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-mono");
    handle.add_css_class("dn-muted");
    handle.add_css_class("dn-inbox-meta");
    handle.set_ellipsize(pango::EllipsizeMode::End);
    handle.set_hexpand(false);
    headline.append(&handle);
    text.append(&headline);
    let hint = gtk::Label::new(Some("New remote"));
    hint.add_css_class("dn-muted");
    hint.set_xalign(0.0);
    text.append(&hint);
    box_.append(&text);
    row.set_child(Some(&box_));
    open_thread_on_click(
        &row,
        sender,
        ThreadRef::Direct {
            username: user.username.clone(),
        },
    );
    row
}

pub struct ThreadHeaderState<'a> {
    pub reference: &'a ThreadRef,
    pub item: Option<&'a ConversationSummary>,
    pub thread: Option<&'a ChatThread>,
    pub me: Option<&'a User>,
    pub archived: bool,
    pub pinned: bool,
    pub muted: bool,
    pub pinned_messages: &'a [Message],
    pub can_unpin: bool,
    pub show_back: bool,
}

#[derive(Clone)]
pub struct ThreadPulls {
    pub read_through: i64,
    pub read_at: Option<DateTime<Utc>>,
    pub members: Vec<(User, i64)>,
}

impl ThreadPulls {
    pub fn from_thread(thread: &ChatThread, me: Option<&str>) -> Self {
        Self {
            read_through: thread.partner_read_through_id,
            read_at: thread.partner_read_at,
            members: thread
                .members
                .iter()
                .filter(|member| me.is_none_or(|id| member.user.id != id))
                .map(|member| (member.user.clone(), member.read_through_id))
                .collect(),
        }
    }

    fn pulled_by(&self, message: &Message) -> Vec<&User> {
        self.members
            .iter()
            .filter(|(user, through)| {
                Some(user.id.as_str()) != message.user_id.as_deref() && *through >= message.id
            })
            .map(|(user, _)| user)
            .collect()
    }

    fn reader_count(&self, message: &Message) -> usize {
        self.members
            .iter()
            .filter(|(user, _)| Some(user.id.as_str()) != message.user_id.as_deref())
            .count()
    }

    fn is_pulled(&self, message: &Message, is_org: bool) -> bool {
        if is_org {
            !self.pulled_by(message).is_empty()
        } else {
            self.read_through >= message.id
        }
    }
}

fn org_thread_meta(member_count: usize) -> String {
    if member_count == 0 {
        "org · – members".into()
    } else {
        format!("org · {member_count} members")
    }
}

pub fn fill_thread_header(header: &gtk::Box, state: ThreadHeaderState<'_>, sender: Sender<AppMsg>) {
    clear_box(header);
    let ThreadHeaderState {
        reference,
        item,
        thread,
        me,
        archived,
        pinned,
        muted,
        pinned_messages,
        can_unpin,
        show_back,
    } = state;
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("dn-thread-who-row");
    row.set_hexpand(true);
    if show_back {
        let back = gtk::Button::from_icon_name("dn-arrow-left-symbolic");
        back.add_css_class("flat");
        back.add_css_class("dn-icon-btn");
        back.set_tooltip_text(Some("All remotes"));
        back.set_valign(gtk::Align::Center);
        pointer(&back);
        let sender = sender.clone();
        back.connect_clicked(move |_| sender.emit(AppMsg::CloseThread));
        row.append(&back);
    }
    let partner = thread
        .and_then(|thread| thread.partner.as_ref())
        .or_else(|| item.and_then(|item| item.partner.as_ref()));
    let identity = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    identity.set_hexpand(true);
    identity.set_valign(gtk::Align::Center);
    identity.add_css_class("dn-thread-who");
    match reference {
        ThreadRef::Direct { username } => {
            identity.append(&avatar_widget(partner, 36, true));
            let names = gtk::Box::new(gtk::Orientation::Vertical, 0);
            names.set_hexpand(true);
            names.set_valign(gtk::Align::Center);
            let name = gtk::Label::new(Some(
                partner
                    .map(User::display_name)
                    .unwrap_or_else(|| username.as_str()),
            ));
            name.add_css_class("dn-name");
            ellipsize_label(&name);
            names.append(&name);
            let handle = gtk::Label::new(Some(&format!("@{username}")));
            handle.add_css_class("dn-handle");
            ellipsize_label(&handle);
            names.append(&handle);
            identity.append(&names);
            let username = username.clone();
            let click = gtk::GestureClick::new();
            click.set_button(1);
            let sender = sender.clone();
            click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                sender.emit(AppMsg::OpenProfile(username.clone()));
            });
            identity.add_controller(click);
            pointer(&identity);
        }
        ThreadRef::Org { name, id } => {
            let members = thread
                .map(|thread| thread.members.as_slice())
                .unwrap_or(&[]);
            let mut people: Vec<&User> = if members.is_empty() {
                item.map(|item| item.members.iter().map(|member| &member.user).collect())
                    .unwrap_or_default()
            } else {
                // API lists maintainers first, then everyone by name (#1234).
                members.iter().map(|member| &member.user).collect()
            };
            if let Some(me) = me {
                if let Some(index) = people.iter().position(|user| user.id == me.id) {
                    let self_user = people.remove(index);
                    people.push(self_user);
                }
            }
            identity.append(&member_stack(&people, 32, 4));
            let names = gtk::Box::new(gtk::Orientation::Vertical, 0);
            names.set_hexpand(true);
            names.set_valign(gtk::Align::Center);
            let title = item
                .map(|item| item.title_for(me))
                .or_else(|| name.clone())
                .unwrap_or_else(|| id.clone());
            let heading = gtk::Label::new(Some(&title));
            heading.add_css_class("dn-name");
            ellipsize_label(&heading);
            names.append(&heading);
            let count = if people.is_empty() {
                item.map(|item| item.member_count(me.map(|user| user.id.as_str())))
                    .unwrap_or(0)
            } else {
                people.len()
            };
            let meta = gtk::Label::new(Some(&org_thread_meta(count)));
            meta.add_css_class("dn-handle");
            ellipsize_label(&meta);
            names.append(&meta);
            identity.append(&names);
        }
    }
    row.append(&identity);
    row.append(&thread_actions_menu(
        reference,
        archived,
        pinned,
        muted,
        sender.clone(),
    ));
    header.append(&row);
    if !pinned_messages.is_empty() {
        header.append(&pinned_messages_bar(pinned_messages, can_unpin, sender));
    }
}

pub fn thread_empty_history(reference: &ThreadRef) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let label = gtk::Label::new(Some(&match reference {
        ThreadRef::Direct { username } => format!("empty history. say hi to @{username}"),
        ThreadRef::Org { .. } => "empty history. say hi to the org".into(),
    }));
    label.add_css_class("dn-mono");
    label.add_css_class("dn-muted");
    label.add_css_class("dn-thread-empty-copy");
    label.set_wrap(true);
    label.set_justify(gtk::Justification::Center);
    label.set_xalign(0.5);
    label.set_hexpand(true);
    row.set_child(Some(&label));
    row
}

#[cfg(test)]
pub fn last_mine_id(messages: &[Message], me: Option<&str>) -> Option<i64> {
    status_message_id(messages, me, false)
}

pub fn status_message_id(messages: &[Message], me: Option<&str>, is_org: bool) -> Option<i64> {
    messages.iter().rev().find_map(|message| {
        if is_chat_event(message) {
            return None;
        }
        if is_org || message.user_id.as_deref() == me {
            Some(message.id)
        } else {
            None
        }
    })
}

fn is_chat_event(message: &Message) -> bool {
    message
        .event
        .as_deref()
        .is_some_and(|event| !event.is_empty())
}

pub fn message_ids(messages: &[Message]) -> Vec<i64> {
    messages.iter().map(|message| message.id).collect()
}

#[derive(Clone, Default)]
pub struct ThreadChrome {
    pub pinned_ids: HashSet<i64>,
    pub can_pin: bool,
    pub people: HashMap<String, User>,
    pub bubbles: BubbleWidth,
}

impl ThreadChrome {
    fn person<'a>(&'a self, id: Option<&str>, nested: Option<&'a User>) -> Option<&'a User> {
        nested.or_else(|| id.and_then(|id| self.people.get(id)))
    }
}

#[derive(Clone)]
pub struct BubbleWidth {
    max: Rc<Cell<i32>>,
    clamps: Rc<RefCell<Vec<adw::Clamp>>>,
}

impl Default for BubbleWidth {
    fn default() -> Self {
        Self {
            max: Rc::new(Cell::new(Self::cap(640))),
            clamps: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl BubbleWidth {
    pub fn cap(pane: i32) -> i32 {
        ((f64::from(pane.max(0)) * 0.75).round() as i32).max(1)
    }

    pub fn bind(&self, probe: &gtk::DrawingArea) {
        let this = self.clone();
        probe.connect_resize(move |_, width, _| {
            if width > 1 {
                this.set_pane_width(width);
            }
        });
    }

    fn set_pane_width(&self, width: i32) {
        let next = Self::cap(width);
        if next == self.max.get() {
            return;
        }
        self.max.set(next);
        self.clamps
            .borrow_mut()
            .retain(|clamp| clamp.parent().is_some());
        for clamp in self.clamps.borrow().iter() {
            clamp.set_maximum_size(next);
            clamp.set_tightening_threshold(next);
        }
    }

    fn wrap(&self, child: &impl IsA<gtk::Widget>, mine: bool) -> gtk::Box {
        let clamp = adw::Clamp::new();
        clamp.add_css_class("dn-message-clamp");
        clamp.set_child(Some(child));
        let max = self.max.get().max(1);
        clamp.set_maximum_size(max);
        clamp.set_tightening_threshold(max);
        clamp.set_hexpand(false);
        clamp.set_hexpand_set(true);
        self.clamps
            .borrow_mut()
            .retain(|known| known.parent().is_some());
        self.clamps.borrow_mut().push(clamp.clone());

        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        line.set_hexpand(true);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        if mine {
            line.append(&spacer);
            line.append(&clamp);
        } else {
            line.append(&clamp);
            line.append(&spacer);
        }
        line
    }
}

pub fn append_thread_messages(
    list: &gtk::ListBox,
    messages: &[Message],
    me: Option<&str>,
    is_org: bool,
    pulls: &ThreadPulls,
    chrome: &ThreadChrome,
    sender: Sender<AppMsg>,
) {
    append_thread_messages_from(list, messages, 0, me, is_org, pulls, chrome, sender);
}

#[allow(clippy::too_many_arguments)]
fn append_thread_messages_from(
    list: &gtk::ListBox,
    messages: &[Message],
    start: usize,
    me: Option<&str>,
    is_org: bool,
    pulls: &ThreadPulls,
    chrome: &ThreadChrome,
    sender: Sender<AppMsg>,
) {
    let status_id = status_message_id(messages, me, is_org);
    let previous = start.checked_sub(1).and_then(|index| messages.get(index));
    let mut last_day = previous
        .and_then(|message| message.created_at)
        .map(day_key)
        .unwrap_or_default();
    let mut last_author = previous
        .filter(|message| {
            message
                .event
                .as_deref()
                .is_none_or(|event| event.is_empty())
        })
        .and_then(|message| message.user_id.clone());
    for (index, message) in messages.iter().enumerate().skip(start) {
        if let Some(created) = message.created_at {
            let day = day_key(created);
            if day != last_day {
                last_day = day;
                last_author = None;
                list.append(&thread_day_row(&day_label(created)));
            }
        }
        if message
            .event
            .as_deref()
            .is_some_and(|event| !event.is_empty())
        {
            last_author = None;
            list.append(&thread_event_row(message, chrome));
            continue;
        }
        let author = message.user_id.clone();
        let starts_group = last_author.as_ref() != author.as_ref();
        let ends_group = messages.get(index + 1).is_none_or(|next| {
            next.user_id != message.user_id
                || next.event.as_deref().is_some_and(|event| !event.is_empty())
                || next.created_at.is_some_and(|at| {
                    message
                        .created_at
                        .is_some_and(|prev| day_key(at) != day_key(prev))
                })
        });
        last_author = author;
        list.append(&message_row(
            message,
            me,
            is_org,
            starts_group,
            ends_group,
            status_id == Some(message.id),
            pulls,
            chrome,
            sender.clone(),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn sync_thread_messages(
    list: &gtk::ListBox,
    previous: &[Message],
    messages: &[Message],
    me: Option<&str>,
    is_org: bool,
    pulls: &ThreadPulls,
    chrome: &ThreadChrome,
    sender: Sender<AppMsg>,
) -> bool {
    let old_ids = message_ids(previous);
    let new_ids = message_ids(messages);
    if old_ids == new_ids {
        refresh_thread_reactions(list, messages, me, &chrome.people, sender.clone());
        if let Some(id) = status_message_id(messages, me, is_org) {
            refresh_latest_meta(list, messages, id, me, is_org, pulls);
        }
        return true;
    }
    if !old_ids.is_empty() && new_ids.starts_with(&old_ids) {
        let last_index = old_ids.len() - 1;
        if !message_ends_group(messages, last_index)
            && status_message_id(messages, me, is_org) != Some(old_ids[last_index])
        {
            hide_message_meta(list, old_ids[last_index]);
        }
        let old_status = status_message_id(previous, me, is_org);
        let new_status = status_message_id(messages, me, is_org);
        if old_status.is_some() && old_status != new_status {
            if let Some(message) = previous
                .iter()
                .find(|message| Some(message.id) == old_status)
            {
                let index = old_ids
                    .iter()
                    .position(|id| Some(*id) == old_status)
                    .unwrap_or(last_index);
                refresh_row_meta(
                    list,
                    message,
                    message.user_id.as_deref() == me,
                    false,
                    message_ends_group(messages, index),
                    is_org,
                    pulls,
                );
            }
        }
        append_thread_messages_from(
            list,
            messages,
            old_ids.len(),
            me,
            is_org,
            pulls,
            chrome,
            sender.clone(),
        );
        refresh_thread_reactions(list, messages, me, &chrome.people, sender);
        return true;
    }
    false
}

fn message_ends_group(messages: &[Message], index: usize) -> bool {
    messages.get(index + 1).is_none_or(|next| {
        next.user_id != messages[index].user_id
            || next.event.as_deref().is_some_and(|event| !event.is_empty())
            || next.created_at.is_some_and(|at| {
                messages[index]
                    .created_at
                    .is_some_and(|prev| day_key(at) != day_key(prev))
            })
    })
}

fn thread_day_row(label: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let chip = gtk::Label::new(Some(label));
    chip.add_css_class("dn-mono");
    chip.add_css_class("dn-muted");
    chip.add_css_class("dn-thread-day");
    chip.set_halign(gtk::Align::Center);
    chip.set_hexpand(true);
    row.set_child(Some(&chip));
    row
}

fn thread_event_row(message: &Message, chrome: &ThreadChrome) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let text = event_line(
        chrome.person(message.user_id.as_deref(), message.user.as_ref()),
        chrome.person(message.subject_id.as_deref(), message.subject.as_ref()),
        message.event.as_deref(),
        message.body.as_deref(),
    );
    let line = gtk::Label::new(Some(&format!("* {text}")));
    line.add_css_class("dn-mono");
    line.add_css_class("dn-muted");
    line.add_css_class("dn-thread-event");
    line.set_ellipsize(pango::EllipsizeMode::End);
    line.set_halign(gtk::Align::Center);
    line.set_hexpand(true);
    row.set_child(Some(&line));
    row
}

#[allow(clippy::too_many_arguments)]
fn message_row(
    message: &Message,
    me: Option<&str>,
    is_org: bool,
    starts_group: bool,
    ends_group: bool,
    shows_status: bool,
    pulls: &ThreadPulls,
    chrome: &ThreadChrome,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_widget_name(&format!("dn-msg-{}", message.id));
    let mine = message.user_id.as_deref() == me;
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.add_css_class("dn-message");
    col.set_halign(gtk::Align::Fill);
    col.set_hexpand(false);
    col.set_margin_top(if starts_group { 8 } else { 2 });
    col.set_margin_bottom(if ends_group { 2 } else { 0 });
    if is_org && !mine && starts_group {
        let who = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        who.add_css_class("dn-message-who");
        who.append(&avatar_widget(message.user.as_ref(), 16, true));
        let name = gtk::Label::new(Some(
            message
                .user
                .as_ref()
                .map(User::display_name)
                .unwrap_or("someone"),
        ));
        name.add_css_class("dn-name");
        name.set_xalign(0.0);
        name.set_ellipsize(pango::EllipsizeMode::End);
        who.append(&name);
        col.append(&who);
    }
    if let Some(reply) = &message.reply_to {
        col.append(&reply_ghost(
            reply,
            mine,
            chrome.person(reply.user_id.as_deref(), reply.user.as_ref()),
        ));
    }
    let bubble = gtk::Box::new(gtk::Orientation::Vertical, 4);
    bubble.add_css_class("dn-message-bubble");
    if mine {
        bubble.add_css_class("mine");
    }
    bubble.set_halign(if mine {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    if let Some(body) = message
        .body
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let text = body::body_widget(
            body,
            if mine {
                "dn-body dn-bubble-body mine"
            } else {
                "dn-body dn-bubble-body"
            },
            body::CapturedMentions::users_only(message.mentions.as_ref()),
            Some(&sender),
            false,
        );
        text.set_hexpand(false);
        bubble.append(&text);
    }
    if !message.images.is_empty() {
        bubble.append(&message_gallery(&message.images));
    }
    if let Some(preview) = &message.link_preview {
        bubble.append(&link_preview_widget(preview, None, sender.clone()));
    }
    if bubble.first_child().is_some() {
        let host = gtk::Overlay::new();
        host.add_css_class("dn-message-bubble-host");
        host.set_overflow(gtk::Overflow::Visible);
        host.set_halign(if mine {
            gtk::Align::End
        } else {
            gtk::Align::Start
        });
        host.set_child(Some(&bubble));
        let pinned = chrome.pinned_ids.contains(&message.id);
        let (hover, hovering, hold) = message_hover_bar(
            message,
            is_org.then_some(MessagePinHover {
                pinned,
                can_toggle: chrome.can_pin,
            }),
            sender.clone(),
        );
        hover.set_halign(if mine {
            gtk::Align::Start
        } else {
            gtk::Align::End
        });
        hover.set_valign(gtk::Align::Start);
        hover.set_margin_top(-14);
        host.add_overlay(&hover);
        col.append(&host);
        bind_message_hover(&row, &hover, hovering, hold);
    }
    col.append(&reaction_row(
        &message.reactions,
        message.id,
        mine,
        me,
        &chrome.people,
        sender.clone(),
    ));
    col.append(&message_meta_line(
        message,
        mine,
        shows_status,
        ends_group,
        is_org,
        pulls,
    ));
    row.set_child(Some(&chrome.bubbles.wrap(&col, mine)));
    row
}

const QUICK_REACTIONS: &[&str] = &["👍", "❤️", "😂", "🎉", "😮", "😢"];

struct MessagePinHover {
    pinned: bool,
    can_toggle: bool,
}

fn hover_icon_btn(icon: &str, tooltip: &str) -> gtk::Button {
    let btn = gtk::Button::from_icon_name(icon);
    btn.add_css_class("flat");
    btn.add_css_class("dn-icon-btn");
    btn.add_css_class("dn-message-hover-btn");
    btn.set_tooltip_text(Some(tooltip));
    btn.set_valign(gtk::Align::Center);
    pointer(&btn);
    btn
}

fn message_hover_bar(
    message: &Message,
    pin: Option<MessagePinHover>,
    sender: Sender<AppMsg>,
) -> (gtk::Box, Rc<Cell<bool>>, Rc<Cell<bool>>) {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    bar.add_css_class("dn-message-hover");
    bar.set_visible(false);

    let id = message.id;
    if let Some(pin) = pin {
        let show = pin.can_toggle || pin.pinned;
        let tooltip = if pin.pinned {
            if pin.can_toggle {
                "Unpin"
            } else {
                "Pinned"
            }
        } else {
            "Pin"
        };
        let btn = hover_icon_btn("dn-pin-symbolic", tooltip);
        btn.set_widget_name("dn-msg-pin");
        btn.set_visible(show);
        btn.set_sensitive(pin.can_toggle);
        if pin.can_toggle {
            btn.connect_clicked({
                let sender = sender.clone();
                move |_| sender.emit(AppMsg::PinThreadMessage(id))
            });
        }
        bar.append(&btn);
    }

    let reply = hover_icon_btn("dn-message-square-reply-symbolic", "Reply");
    let reply_msg = message.clone();
    reply.connect_clicked({
        let sender = sender.clone();
        move |_| sender.emit(AppMsg::ReplyToRemote(reply_msg.clone()))
    });
    bar.append(&reply);

    let react = gtk::MenuButton::new();
    react.add_css_class("flat");
    react.add_css_class("dn-icon-btn");
    react.add_css_class("dn-message-hover-btn");
    react.set_icon_name("dn-smile-symbolic");
    react.set_tooltip_text(Some("React"));
    react.set_always_show_arrow(false);
    react.set_valign(gtk::Align::Center);
    pointer(&react);
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Top);
    let picks = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    picks.set_margin_top(4);
    picks.set_margin_bottom(4);
    picks.set_margin_start(4);
    picks.set_margin_end(4);
    for glyph in QUICK_REACTIONS {
        let btn = gtk::Button::with_label(glyph);
        btn.add_css_class("flat");
        btn.add_css_class("dn-reaction-pick");
        pointer(&btn);
        let glyph = (*glyph).to_string();
        let popover = popover.clone();
        let sender = sender.clone();
        btn.connect_clicked(move |_| {
            sender.emit(AppMsg::ReactToRemote {
                id,
                emoji: glyph.clone(),
            });
            popover.popdown();
        });
        picks.append(&btn);
    }
    popover.set_child(Some(&picks));
    react.set_popover(Some(&popover));
    bar.append(&react);

    let hovering = Rc::new(Cell::new(false));
    let hold = Rc::new(Cell::new(false));
    popover.connect_map({
        let bar = bar.clone();
        let hold = hold.clone();
        move |_| {
            hold.set(true);
            bar.set_visible(true);
        }
    });
    popover.connect_unmap({
        let bar = bar.clone();
        let hovering = hovering.clone();
        let hold = hold.clone();
        move |_| {
            hold.set(false);
            bar.set_visible(hovering.get());
        }
    });
    (bar, hovering, hold)
}

fn bind_message_hover(
    row: &gtk::ListBoxRow,
    bar: &gtk::Box,
    hovering: Rc<Cell<bool>>,
    hold: Rc<Cell<bool>>,
) {
    let motion = gtk::EventControllerMotion::new();
    motion.connect_enter({
        let bar = bar.clone();
        let hovering = hovering.clone();
        move |controller, _, _| {
            if !is_mouse_hover(controller) {
                return;
            }
            hovering.set(true);
            bar.set_visible(true);
        }
    });
    motion.connect_leave({
        let bar = bar.clone();
        let hovering = hovering.clone();
        let hold = hold.clone();
        move |_| {
            hovering.set(false);
            bar.set_visible(hold.get());
        }
    });
    row.add_controller(motion);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReactionChip {
    emoji: String,
    count: usize,
    is_mine: bool,
    user_ids: Vec<String>,
}

fn summarize_reactions(reactions: &[MessageReaction], me: Option<&str>) -> Vec<ReactionChip> {
    let mut chips = Vec::new();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    for reaction in reactions {
        let emoji = reaction.emoji.trim();
        if emoji.is_empty() || reaction.user_id.is_empty() {
            continue;
        }
        if let Some(&index) = index_of.get(emoji) {
            let chip: &mut ReactionChip = &mut chips[index];
            chip.count += 1;
            chip.is_mine |= me == Some(reaction.user_id.as_str());
            if !chip.user_ids.iter().any(|id| id == &reaction.user_id) {
                chip.user_ids.push(reaction.user_id.clone());
            }
        } else {
            index_of.insert(emoji.to_owned(), chips.len());
            chips.push(ReactionChip {
                emoji: emoji.to_owned(),
                count: 1,
                is_mine: me == Some(reaction.user_id.as_str()),
                user_ids: vec![reaction.user_id.clone()],
            });
        }
    }
    chips
}

fn reaction_row(
    reactions: &[MessageReaction],
    id: i64,
    mine: bool,
    me: Option<&str>,
    people: &HashMap<String, User>,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row.add_css_class("dn-message-reacts");
    row.set_widget_name("dn-message-reacts");
    row.set_halign(if mine {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    fill_reaction_chips(&row, reactions, id, me, people, sender);
    row
}

fn fill_reaction_chips(
    row: &gtk::Box,
    reactions: &[MessageReaction],
    id: i64,
    me: Option<&str>,
    people: &HashMap<String, User>,
    sender: Sender<AppMsg>,
) {
    while let Some(child) = row.first_child() {
        row.remove(&child);
    }
    let chips = summarize_reactions(reactions, me);
    for chip in &chips {
        let btn = gtk::Button::new();
        btn.add_css_class("flat");
        btn.add_css_class("dn-reaction-chip");
        if chip.is_mine {
            btn.add_css_class("mine");
        }
        let label = gtk::Label::new(Some(&format!("{} {}", chip.emoji, chip.count)));
        btn.set_child(Some(&label));
        btn.set_tooltip_text(Some(&reaction_tooltip(chip, people)));
        pointer(&btn);
        let emoji = chip.emoji.clone();
        let sender = sender.clone();
        btn.connect_clicked(move |_| {
            sender.emit(AppMsg::ReactToRemote {
                id,
                emoji: emoji.clone(),
            });
        });
        row.append(&btn);
    }
    row.set_visible(!chips.is_empty());
}

fn reaction_tooltip(chip: &ReactionChip, people: &HashMap<String, User>) -> String {
    chip.user_ids
        .iter()
        .map(|id| {
            people
                .get(id)
                .map(User::display_name)
                .unwrap_or("someone")
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn refresh_message_reactions(
    list: &gtk::ListBox,
    id: i64,
    reactions: &[MessageReaction],
    me: Option<&str>,
    people: &HashMap<String, User>,
    sender: Sender<AppMsg>,
) {
    let Some(row) = named_row(list, &format!("dn-msg-{id}")) else {
        return;
    };
    let Some(widget) = find_named(row.upcast_ref(), "dn-message-reacts") else {
        return;
    };
    let Ok(box_) = widget.downcast::<gtk::Box>() else {
        return;
    };
    fill_reaction_chips(&box_, reactions, id, me, people, sender);
}

fn refresh_thread_reactions(
    list: &gtk::ListBox,
    messages: &[Message],
    me: Option<&str>,
    people: &HashMap<String, User>,
    sender: Sender<AppMsg>,
) {
    for message in messages {
        refresh_message_reactions(
            list,
            message.id,
            &message.reactions,
            me,
            people,
            sender.clone(),
        );
    }
}

fn member_stack(users: &[&User], size: i32, max: usize) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.add_css_class("dn-member-stack");
    row.set_valign(gtk::Align::Center);
    let shown = users.len().min(max);
    for (index, user) in users.iter().take(shown).enumerate() {
        let avatar = round_stack_avatar(Some(user), size);
        if index > 0 {
            avatar.set_margin_start(-(size / 4));
        }
        row.append(&avatar);
    }
    let rest = users.len().saturating_sub(shown);
    if rest > 0 {
        let more = gtk::Label::new(Some(&format!("+{rest}")));
        more.add_css_class("dn-mono");
        more.add_css_class("dn-muted");
        more.add_css_class("dn-member-more");
        more.set_size_request(size, size);
        more.set_margin_start(-(size / 4));
        more.set_justify(gtk::Justification::Center);
        row.append(&more);
    }
    if shown == 0 {
        row.append(&round_stack_avatar(None, size));
    }
    row.upcast()
}

fn thread_actions_menu(
    reference: &ThreadRef,
    archived: bool,
    pinned: bool,
    muted: bool,
    sender: Sender<AppMsg>,
) -> gtk::MenuButton {
    let more = gtk::MenuButton::new();
    more.add_css_class("flat");
    more.add_css_class("dn-icon-btn");
    more.add_css_class("dn-thread-menu");
    more.set_icon_name("dn-ellipsis-symbolic");
    more.set_tooltip_text(Some("More"));
    more.set_always_show_arrow(false);
    more.set_halign(gtk::Align::End);
    more.set_valign(gtk::Align::Center);
    pointer(&more);
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list.set_margin_top(4);
    list.set_margin_bottom(4);
    list.set_margin_start(4);
    list.set_margin_end(4);
    if let ThreadRef::Direct { username } = reference {
        let username = username.clone();
        let sender = sender.clone();
        list.append(&user_menu_item(
            "dn-user-round-symbolic",
            "View profile",
            {
                let sender = sender.clone();
                let username = username.clone();
                move || sender.emit(AppMsg::OpenProfile(username.clone()))
            },
            &popover,
        ));
    }
    list.append(&user_menu_item(
        "dn-pin-symbolic",
        if pinned { "Unpin" } else { "Pin" },
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::PinRemote)
        },
        &popover,
    ));
    list.append(&user_menu_item(
        "dn-archive-symbolic",
        if archived { "Pop" } else { "Stash" },
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::StashRemote)
        },
        &popover,
    ));
    list.append(&user_menu_item(
        "dn-volume-x-symbolic",
        if muted { "Unmute" } else { "Mute" },
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::MuteRemote)
        },
        &popover,
    ));
    let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    sep.set_margin_top(4);
    sep.set_margin_bottom(4);
    list.append(&sep);
    match reference {
        ThreadRef::Org { .. } => {
            let item = user_menu_item(
                "dn-log-out-symbolic",
                "Leave org",
                {
                    let sender = sender.clone();
                    move || sender.emit(AppMsg::LeaveOrg)
                },
                &popover,
            );
            item.add_css_class("dn-destructive-item");
            list.append(&item);
        }
        ThreadRef::Direct { username } => {
            let item = user_menu_item(
                "dn-ban-symbolic",
                &format!("Block @{username}"),
                {
                    let sender = sender.clone();
                    move || sender.emit(AppMsg::BlockRemote)
                },
                &popover,
            );
            item.add_css_class("dn-destructive-item");
            list.append(&item);
        }
    }
    popover.set_child(Some(&list));
    more.set_popover(Some(&popover));
    more
}

fn message_snippet(message: &Message) -> String {
    if let Some(body) = message
        .body
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return body.to_owned();
    }
    match message.images.len() {
        0 => "Message".into(),
        1 => "Image".into(),
        n => format!("{n} images"),
    }
}

/// Mentions bell for an org Remotes composer: count badge, newest-first list, jump / mark-all actions.
pub fn fill_org_mentions_bell(
    button: &gtk::MenuButton,
    mentions: &[Message],
    count: i64,
    sender: Sender<AppMsg>,
) {
    let count = count.max(mentions.len() as i64);
    let tip = if count > 0 {
        format!(
            "{} {}",
            format_count(count),
            if count == 1 { "mention" } else { "mentions" }
        )
    } else {
        "Mentions".into()
    };
    button.set_tooltip_text(Some(&tip));

    let trigger = gtk::Overlay::new();
    trigger.set_overflow(gtk::Overflow::Visible);
    let icon = gtk::Image::from_icon_name("dn-bell-symbolic");
    icon.set_pixel_size(20);
    trigger.set_child(Some(&icon));
    let badge = gtk::Label::new(Some(&badge_text(count)));
    badge.add_css_class("dn-nav-badge");
    badge.add_css_class("dn-mentions-badge");
    badge.set_halign(gtk::Align::End);
    badge.set_valign(gtk::Align::Start);
    badge.set_can_target(false);
    badge.set_visible(count > 0);
    trigger.add_overlay(&badge);
    button.set_child(Some(&trigger));

    let popover = gtk::Popover::new();
    popover.set_position(gtk::PositionType::Top);
    popover.set_has_arrow(false);
    popover.add_css_class("dn-mentions-popover");

    let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
    panel.set_size_request(320, -1);
    panel.add_css_class("dn-mentions-panel");

    let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    head.add_css_class("dn-mentions-panel-head");
    head.set_margin_start(12);
    head.set_margin_end(12);
    head.set_margin_top(10);
    head.set_margin_bottom(10);
    let title = gtk::Label::new(Some("Mentions"));
    title.add_css_class("dn-name");
    title.set_xalign(0.0);
    head.append(&title);
    let count_label = gtk::Label::new(Some(&format_count(count)));
    count_label.add_css_class("dn-mono");
    count_label.add_css_class("dn-muted");
    head.append(&count_label);
    if !mentions.is_empty() {
        let mark_all = gtk::Button::with_label("mark all read");
        mark_all.add_css_class("flat");
        mark_all.add_css_class("dn-mono");
        mark_all.set_halign(gtk::Align::End);
        mark_all.set_hexpand(true);
        mark_all.connect_clicked({
            let sender = sender.clone();
            let popover = popover.clone();
            move |_| {
                popover.popdown();
                sender.emit(AppMsg::ClearOrgMentions(None));
            }
        });
        head.append(&mark_all);
    }
    panel.append(&head);

    if mentions.is_empty() {
        let empty = gtk::Label::new(Some("no new mentions"));
        empty.add_css_class("dn-mono");
        empty.add_css_class("dn-muted");
        empty.set_margin_top(32);
        empty.set_margin_bottom(32);
        empty.set_halign(gtk::Align::Center);
        panel.append(&empty);
    } else {
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_min_content_height(80);
        scroll.set_max_content_height(360);
        scroll.set_propagate_natural_height(true);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for message in mentions {
            list.append(&org_mention_row(message, sender.clone(), &popover));
        }
        scroll.set_child(Some(&list));
        panel.append(&scroll);
    }

    popover.set_child(Some(&panel));
    button.set_popover(Some(&popover));
}

fn org_mention_row(
    message: &Message,
    sender: Sender<AppMsg>,
    popover: &gtk::Popover,
) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.add_css_class("dn-mentions-item");
    row.set_margin_start(12);
    row.set_margin_end(12);
    row.set_margin_top(10);
    row.set_margin_bottom(10);
    row.append(&avatar_widget(message.user.as_ref(), 28, false));
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let who = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let name = gtk::Label::new(Some(
        message
            .user
            .as_ref()
            .map(User::display_name)
            .unwrap_or("someone"),
    ));
    name.add_css_class("dn-name");
    name.set_hexpand(true);
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    who.append(&name);
    let stamp = gtk::Label::new(Some(&relative_time(message.created_at)));
    stamp.add_css_class("dn-mono");
    stamp.add_css_class("dn-muted");
    who.append(&stamp);
    text.append(&who);
    let body = gtk::Label::new(Some(&message_snippet(message)));
    body.add_css_class("dn-muted");
    body.set_xalign(0.0);
    body.set_wrap(true);
    body.set_wrap_mode(pango::WrapMode::WordChar);
    body.set_lines(2);
    body.set_ellipsize(pango::EllipsizeMode::End);
    text.append(&body);
    row.append(&text);

    let id = message.id;
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.connect_pressed({
        let sender = sender.clone();
        let popover = popover.clone();
        move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            popover.popdown();
            sender.emit(AppMsg::JumpToOrgMention(id));
        }
    });
    row.add_controller(click);
    pointer(&row);
    row.upcast()
}

fn pinned_banner_label(count: usize) -> String {
    format!("pinned · {count}")
}

fn sorted_pinned(messages: &[Message]) -> Vec<Message> {
    let mut items = messages.to_vec();
    items.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    items
}

fn pinned_messages_bar(
    messages: &[Message],
    can_unpin: bool,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let messages = sorted_pinned(messages);
    let latest = messages.first().cloned();
    let trigger = gtk::MenuButton::new();
    trigger.add_css_class("flat");
    trigger.add_css_class("dn-pinned-bar");
    trigger.set_always_show_arrow(false);
    trigger.set_hexpand(true);
    trigger.set_halign(gtk::Align::Fill);
    pointer(&trigger);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bar.append(&named_icon("dn-pin-symbolic", 14));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.set_hexpand(true);
    let title = gtk::Label::new(Some(&pinned_banner_label(messages.len())));
    title.add_css_class("dn-name");
    title.set_xalign(0.0);
    col.append(&title);
    if let Some(latest) = &latest {
        let author = latest
            .user
            .as_ref()
            .map(User::display_name)
            .unwrap_or("someone");
        let preview = gtk::Label::new(Some(&format!("{author}  {}", message_snippet(latest))));
        preview.add_css_class("dn-muted");
        preview.set_xalign(0.0);
        preview.set_ellipsize(pango::EllipsizeMode::End);
        col.append(&preview);
    }
    bar.append(&col);
    trigger.set_child(Some(&bar));
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    popover.set_child(Some(&pinned_panel(&messages, can_unpin, sender, &popover)));
    trigger.set_popover(Some(&popover));
    trigger.upcast()
}

fn pinned_panel(
    messages: &[Message],
    can_unpin: bool,
    sender: Sender<AppMsg>,
    popover: &gtk::Popover,
) -> gtk::Widget {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.add_css_class("dn-pinned-panel");
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    head.add_css_class("dn-pinned-panel-head");
    let title = gtk::Label::new(Some("Pinned messages"));
    title.add_css_class("dn-name");
    title.set_hexpand(true);
    title.set_xalign(0.0);
    head.append(&title);
    let count = gtk::Label::new(Some(&messages.len().to_string()));
    count.add_css_class("dn-muted");
    head.append(&count);
    col.append(&head);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    for message in messages {
        list.append(&pinned_item(message, can_unpin, sender.clone(), popover));
    }
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_max_content_height(360);
    scroll.set_propagate_natural_height(true);
    scroll.set_child(Some(&list));
    col.append(&scroll);
    col.upcast()
}

fn pinned_item(
    message: &Message,
    can_unpin: bool,
    sender: Sender<AppMsg>,
    popover: &gtk::Popover,
) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("dn-pinned-item");
    let jump = gtk::Box::new(gtk::Orientation::Vertical, 4);
    jump.set_hexpand(true);
    let who = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    who.append(&avatar_widget(message.user.as_ref(), 20, true));
    let name = gtk::Label::new(Some(
        message
            .user
            .as_ref()
            .map(User::display_name)
            .unwrap_or("someone"),
    ));
    name.add_css_class("dn-name");
    name.set_hexpand(true);
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    who.append(&name);
    jump.append(&who);
    let body = gtk::Label::new(Some(&message_snippet(message)));
    body.add_css_class("dn-muted");
    body.set_xalign(0.0);
    body.set_wrap(true);
    body.set_wrap_mode(pango::WrapMode::WordChar);
    body.set_max_width_chars(48);
    jump.append(&body);
    let id = message.id;
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.connect_pressed({
        let sender = sender.clone();
        let popover = popover.clone();
        move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            popover.popdown();
            sender.emit(AppMsg::JumpToThreadMessage(id));
        }
    });
    jump.add_controller(click);
    pointer(&jump);
    row.append(&jump);
    let reply = hover_icon_btn("dn-message-square-reply-symbolic", "Reply");
    let reply_msg = message.clone();
    reply.connect_clicked({
        let sender = sender.clone();
        let popover = popover.clone();
        move |_| {
            popover.popdown();
            sender.emit(AppMsg::ReplyToRemote(reply_msg.clone()));
        }
    });
    row.append(&reply);
    if can_unpin {
        let unpin = hover_icon_btn("dn-pin-symbolic", "Unpin message");
        let id = message.id;
        unpin.connect_clicked({
            let sender = sender.clone();
            let popover = popover.clone();
            move |_| {
                popover.popdown();
                sender.emit(AppMsg::PinThreadMessage(id));
            }
        });
        row.append(&unpin);
    }
    row.upcast()
}

pub fn confirm_pin_org_message(id: i64, sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some("Pin for the whole org?"),
        Some(
            "Everyone in the org sees pinned messages, including people added without Share history, who can't read anything pushed before they joined.",
        ),
    );
    let check = gtk::CheckButton::with_label("Don't show this again");
    check.set_margin_top(8);
    dialog.set_extra_child(Some(&check));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("pin", "Pin message");
    dialog.set_response_appearance("pin", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("pin"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "pin" {
            sender.emit(AppMsg::ConfirmPinThreadMessage {
                id,
                dismiss: check.is_active(),
            });
        }
    });
    dialog.present(toplevel().as_ref());
}

fn find_named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    if widget.widget_name() == name {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        if let Some(found) = find_named(&node, name) {
            return Some(found);
        }
        child = node.next_sibling();
    }
    None
}

pub fn refresh_thread_pins(list: &gtk::ListBox, pinned: &HashSet<i64>, can_pin: bool) {
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        index += 1;
        let name = row.widget_name();
        let Some(id) = name
            .strip_prefix("dn-msg-")
            .and_then(|id| id.parse::<i64>().ok())
        else {
            continue;
        };
        let Some(pin) = find_named(row.upcast_ref(), "dn-msg-pin") else {
            continue;
        };
        let Ok(btn) = pin.downcast::<gtk::Button>() else {
            continue;
        };
        let is_pinned = pinned.contains(&id);
        btn.set_visible(can_pin || is_pinned);
        btn.set_sensitive(can_pin);
        btn.set_tooltip_text(Some(if is_pinned {
            if can_pin {
                "Unpin"
            } else {
                "Pinned"
            }
        } else {
            "Pin"
        }));
    }
}

pub fn scroll_to_thread_message(
    scroll: &gtk::ScrolledWindow,
    list: &gtk::ListBox,
    id: i64,
) -> bool {
    let Some(row) = named_row(list, &format!("dn-msg-{id}")) else {
        return false;
    };
    row.add_css_class("dn-flash");
    let clear = row.clone();
    glib::timeout_add_local(Duration::from_millis(1200), move || {
        clear.remove_css_class("dn-flash");
        glib::ControlFlow::Break
    });
    if let Some(bounds) = row.compute_bounds(list) {
        let adj = scroll.vadjustment();
        let target = (f64::from(bounds.y())).clamp(
            adj.lower(),
            (adj.upper() - adj.page_size()).max(adj.lower()),
        );
        adj.set_value(target);
    }
    row.grab_focus();
    true
}

fn message_meta_line(
    message: &Message,
    mine: bool,
    shows_status: bool,
    ends_group: bool,
    is_org: bool,
    pulls: &ThreadPulls,
) -> gtk::Widget {
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    line.add_css_class("dn-message-meta");
    line.set_halign(if mine {
        gtk::Align::End
    } else {
        gtk::Align::Start
    });
    line.set_widget_name("dn-message-meta");
    fill_message_meta(
        &line,
        message,
        mine,
        shows_status,
        ends_group,
        is_org,
        pulls,
    );
    line.upcast()
}

fn fill_message_meta(
    line: &gtk::Box,
    message: &Message,
    mine: bool,
    shows_status: bool,
    ends_group: bool,
    is_org: bool,
    pulls: &ThreadPulls,
) {
    while let Some(child) = line.first_child() {
        line.remove(&child);
    }
    if shows_status {
        let pulled = pulls.is_pulled(message, is_org);
        let pulled_by = if is_org {
            pulls.pulled_by(message)
        } else {
            Vec::new()
        };
        let status = if pulled { "pulled" } else { "pushed" };
        let copy = if status == "pulled" && !is_org {
            match pulls.read_at {
                Some(at) => format!("pulled {}", clock_time(Some(at))),
                None => "pulled".into(),
            }
        } else if status == "pulled" && !pulled_by.is_empty() {
            "pulled by".into()
        } else {
            status.into()
        };
        let label = gtk::Label::new(Some(&copy));
        label.add_css_class("dn-mono");
        label.add_css_class("dn-muted");
        line.append(&label);
        if !pulled_by.is_empty() {
            line.append(&pulled_by_stack(&pulled_by, pulls.reader_count(message)));
        }
        line.set_visible(true);
        return;
    }
    if ends_group {
        let time = gtk::Label::new(Some(&clock_time(message.created_at)));
        time.add_css_class("dn-mono");
        time.add_css_class("dn-muted");
        time.set_xalign(if mine { 1.0 } else { 0.0 });
        line.append(&time);
        line.set_visible(true);
        return;
    }
    line.set_visible(false);
}

fn pulled_by_stack(users: &[&User], total: usize) -> gtk::Widget {
    if users.len() == total && total > 3 {
        let everyone = gtk::Label::new(Some("everyone"));
        everyone.add_css_class("dn-mono");
        everyone.add_css_class("dn-muted");
        let names = users
            .iter()
            .map(|user| format!("@{}", user.username))
            .collect::<Vec<_>>()
            .join(", ");
        everyone.set_tooltip_text(Some(&names));
        return everyone.upcast();
    }
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.add_css_class("dn-pulled-by");
    let names = users
        .iter()
        .map(|user| format!("@{}", user.username))
        .collect::<Vec<_>>()
        .join(", ");
    row.set_tooltip_text(Some(&names));
    for (index, user) in users.iter().take(5).enumerate() {
        let avatar = round_stack_avatar(Some(user), 14);
        if index > 0 {
            avatar.set_margin_start(-4);
        }
        row.append(&avatar);
    }
    if users.len() > 5 {
        let extra = gtk::Label::new(Some(&format!("+{}", users.len() - 5)));
        extra.add_css_class("dn-mono");
        extra.add_css_class("dn-muted");
        extra.set_margin_start(4);
        row.append(&extra);
    }
    row.upcast()
}

fn refresh_latest_meta(
    list: &gtk::ListBox,
    messages: &[Message],
    id: i64,
    me: Option<&str>,
    is_org: bool,
    pulls: &ThreadPulls,
) {
    let Some(message) = messages.iter().find(|message| message.id == id) else {
        return;
    };
    refresh_row_meta(
        list,
        message,
        message.user_id.as_deref() == me,
        true,
        true,
        is_org,
        pulls,
    );
}

fn refresh_row_meta(
    list: &gtk::ListBox,
    message: &Message,
    mine: bool,
    shows_status: bool,
    ends_group: bool,
    is_org: bool,
    pulls: &ThreadPulls,
) {
    let Some(row) = named_row(list, &format!("dn-msg-{}", message.id)) else {
        return;
    };
    let Some(widget) = find_named(row.upcast_ref(), "dn-message-meta") else {
        return;
    };
    let Ok(line) = widget.downcast::<gtk::Box>() else {
        return;
    };
    fill_message_meta(
        &line,
        message,
        mine,
        shows_status,
        ends_group,
        is_org,
        pulls,
    );
}

fn hide_message_meta(list: &gtk::ListBox, id: i64) {
    let Some(row) = named_row(list, &format!("dn-msg-{id}")) else {
        return;
    };
    if let Some(widget) = find_named(row.upcast_ref(), "dn-message-meta") {
        widget.set_visible(false);
    }
}

fn named_row(list: &gtk::ListBox, name: &str) -> Option<gtk::ListBoxRow> {
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        if row.widget_name() == name {
            return Some(row);
        }
        index += 1;
    }
    None
}

pub fn confirm_leave_org(title: &str, sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Leave {title}?")),
        Some(
            "You stop seeing the org and its history. A maintainer would have to add you back. If you are its only maintainer, the longest-standing member takes over.",
        ),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("leave", "Leave");
    dialog.set_response_appearance("leave", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "leave" {
            sender.emit(AppMsg::ConfirmLeaveOrg);
        }
    });
    dialog.present(toplevel().as_ref());
}

pub fn confirm_block_developer(username: &str, sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Block @{username}?")),
        Some(
            "You'll stop following each other. Neither of you will be able to message, follow, reply to, or star the other, or see each other's commits. They won't be told, but they'll see your profile as unavailable. You can unblock them any time from your settings.",
        ),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("block", "Block");
    dialog.set_response_appearance("block", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let username = username.to_owned();
    dialog.connect_response(None, move |_, response| {
        if response == "block" {
            sender.emit(AppMsg::BlockUser(username.clone()));
        }
    });
    dialog.present(toplevel().as_ref());
}

pub fn confirm_block_user(username: &str, sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Block @{username}?")),
        Some(
            "This conversation goes away for both of you, and neither of you can message, follow, reply to, or star the other. They won't be told. You can unblock them any time from your settings.",
        ),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("block", "Block");
    dialog.set_response_appearance("block", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "block" {
            sender.emit(AppMsg::ConfirmBlockRemote);
        }
    });
    dialog.present(toplevel().as_ref());
}

fn reply_ghost(
    reply: &devnull_api::MessageReply,
    mine: bool,
    author: Option<&User>,
) -> gtk::Widget {
    let ghost = gtk::Box::new(gtk::Orientation::Vertical, 0);
    ghost.add_css_class("dn-reply-ghost");
    if mine {
        ghost.add_css_class("mine");
    }
    ghost.append(&lane_named_label(
        author,
        author.map(User::display_name).unwrap_or("someone"),
    ));
    let snippet = reply
        .body
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if reply.images_count > 1 {
                format!("{} images", reply.images_count)
            } else if reply.images_count > 0 {
                "Image".into()
            } else {
                String::new()
            }
        });
    if !snippet.is_empty() {
        let body = gtk::Label::new(Some(&snippet));
        body.add_css_class("dn-muted");
        body.set_xalign(0.0);
        body.set_ellipsize(pango::EllipsizeMode::End);
        ghost.append(&body);
    }
    ghost.upcast()
}

fn link_preview_widget(
    preview: &LinkPreview,
    commit_id: Option<&str>,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
    wrap.set_hexpand(true);
    fill_link_preview(&wrap, preview, sender.clone());
    if preview.is_pending.unwrap_or(false) {
        if let Some(id) = commit_id.map(ToOwned::to_owned) {
            poll_link_preview(id, wrap.clone(), sender);
        }
    }
    wrap.upcast()
}

fn poll_link_preview(commit_id: String, wrap: gtk::Box, sender: Sender<AppMsg>) {
    let weak = glib::SendWeakRef::from(wrap.downgrade());
    relm4::spawn(async move {
        let Ok(client) = Client::unsigned() else {
            return;
        };
        for delay in [1000_u64, 2000, 3000, 5000, 8000, 13000] {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            let Ok(Some(preview)) = client.commit_link_preview(&commit_id).await else {
                continue;
            };
            if preview.is_pending.unwrap_or(false) {
                continue;
            }
            let sender = sender.clone();
            let weak = weak.clone();
            glib::MainContext::default().invoke(move || {
                if let Some(wrap) = weak.upgrade() {
                    fill_link_preview(&wrap, &preview, sender);
                }
            });
            return;
        }
        let weak = weak.clone();
        glib::MainContext::default().invoke(move || {
            if let Some(wrap) = weak.upgrade() {
                while let Some(child) = wrap.first_child() {
                    wrap.remove(&child);
                }
            }
        });
    });
}

fn fill_link_preview(wrap: &gtk::Box, preview: &LinkPreview, sender: Sender<AppMsg>) {
    while let Some(child) = wrap.first_child() {
        wrap.remove(&child);
    }
    let synthesized = youtube_embed_from_url(&preview.url);
    let has_src = |embed: &Embed| {
        embed
            .src
            .as_deref()
            .map(str::trim)
            .is_some_and(|src| !src.is_empty())
    };
    let embed = preview
        .embed
        .as_ref()
        .filter(|embed| has_src(embed))
        .or(synthesized.as_ref());
    if let Some(embed) = embed {
        wrap.append(&embed_card(preview, embed, sender));
        return;
    }
    if preview.is_pending.unwrap_or(false) {
        wrap.append(&link_skeleton());
        return;
    }
    if preview.title.as_deref().is_none_or(str::is_empty) {
        return;
    }
    wrap.append(&og_card(preview, sender));
}

fn link_skeleton() -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.add_css_class("dn-link-card");
    let thumb = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    thumb.add_css_class("dn-link-thumb");
    thumb.add_css_class("dn-skeleton-block");
    thumb.add_css_class("dn-skeleton-pulse");
    thumb.set_size_request(80, 80);
    row.append(&thumb);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 6);
    col.set_valign(gtk::Align::Center);
    col.set_hexpand(true);
    for class in ["dn-skeleton-line", "dn-skeleton-line", "dn-skeleton-line"] {
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        line.add_css_class(class);
        line.add_css_class("dn-skeleton-pulse");
        line.set_size_request(-1, 10);
        line.set_hexpand(true);
        col.append(&line);
    }
    row.append(&col);
    row.upcast()
}

fn og_card(preview: &LinkPreview, sender: Sender<AppMsg>) -> gtk::Widget {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-link-card");
    pointer(&btn);
    let url = preview.url.clone();
    btn.connect_clicked(move |_| sender.emit(AppMsg::OpenWeb(url.clone())));
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    if let Some(image) = preview.image_url.as_deref() {
        let pic = gtk::Picture::new();
        pic.add_css_class("dn-link-thumb");
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_size_request(80, 80);
        images::bind_picture(&pic, Some(image));
        row.append(&pic);
    }
    row.append(&link_details(
        preview
            .site_name
            .as_deref()
            .unwrap_or(&hostname(&preview.url)),
        preview.title.as_deref(),
        preview.description.as_deref(),
    ));
    btn.set_child(Some(&row));
    btn.upcast()
}

fn embed_card(preview: &LinkPreview, embed: &Embed, sender: Sender<AppMsg>) -> gtk::Widget {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    card.add_css_class("dn-embed");
    card.set_hexpand(true);
    card.set_halign(gtk::Align::Fill);
    card.set_overflow(gtk::Overflow::Hidden);
    pointer(&card);
    let poster = prefer_youtube_poster(preview.image_url.as_deref().or(embed.poster.as_deref()));
    let embed_src = embed
        .src
        .as_deref()
        .map(str::trim)
        .filter(|src| !src.is_empty())
        .map(str::to_owned);
    let is_video = embed.kind.as_deref() == Some("video")
        || embed
            .aspect_ratio
            .as_deref()
            .is_some_and(|ratio| !ratio.is_empty())
        || youtube_video_id(&preview.url).is_some();
    if is_video {
        let ratio = parse_aspect(embed.aspect_ratio.as_deref()).unwrap_or(16.0 / 9.0);
        // Poster must be the AspectFrame child (like before) — wrapping it in a
        // Button collapses the frame height so the preview never appears.
        let frame = gtk::AspectFrame::new(0.5, 0.5, ratio, false);
        frame.set_obey_child(false);
        frame.add_css_class("dn-embed-frame");
        frame.set_hexpand(true);
        frame.set_halign(gtk::Align::Fill);
        frame.set_size_request(-1, 240);
        let stage = gtk::Overlay::new();
        stage.add_css_class("dn-embed-stage");
        stage.set_hexpand(true);
        stage.set_vexpand(true);
        stage.set_halign(gtk::Align::Fill);
        stage.set_valign(gtk::Align::Fill);
        stage.set_size_request(-1, 240);
        stage.set_child(Some(&play_poster(poster.as_deref(), true)));
        if let Some(src) = embed_src.clone() {
            // Capture+Claim so the commit row doesn't open the thread instead.
            let click = gtk::GestureClick::new();
            click.set_button(1);
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let stage_play = stage.clone();
            let open_url = preview.url.clone();
            let open_sender = sender.clone();
            click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                play_embed(&stage_play, &src, &open_url, &open_sender);
            });
            stage.add_controller(click);
        } else {
            open_on_click(&stage, Some(&preview.url), &sender);
        }
        frame.set_child(Some(&stage));
        if ratio < 1.0 {
            frame.add_css_class("dn-embed-tall");
            frame.set_halign(gtk::Align::Center);
            frame.set_hexpand(false);
            let clamp = adw::Clamp::new();
            clamp.set_maximum_size(320);
            clamp.set_tightening_threshold(320);
            clamp.set_hexpand(true);
            clamp.set_child(Some(&frame));
            card.append(&clamp);
        } else {
            card.append(&frame);
        }
    } else {
        card.add_css_class("dn-embed-audio");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let thumb = play_poster(poster.as_deref(), false);
        if let Some(src) = embed_src.clone() {
            let click = gtk::GestureClick::new();
            click.set_button(1);
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let card_play = card.clone();
            let preview_url = preview.url.clone();
            let sender_play = sender.clone();
            let embed = embed.clone();
            let preview = preview.clone();
            click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                #[cfg(target_os = "linux")]
                {
                    while let Some(child) = card_play.first_child() {
                        card_play.remove(&child);
                    }
                    card_play.remove_css_class("dn-embed-audio");
                    let frame = gtk::AspectFrame::new(0.5, 0.5, 16.0 / 9.0, false);
                    frame.set_obey_child(false);
                    frame.add_css_class("dn-embed-frame");
                    frame.set_hexpand(true);
                    frame.set_size_request(-1, 240);
                    frame.set_child(Some(&embed_player(&src)));
                    card_play.append(&frame);
                    let details = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    details.add_css_class("dn-embed-details");
                    details.append(&embed_details(&preview, &embed));
                    open_on_click(&details, Some(&preview_url), &sender_play);
                    card_play.append(&details);
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (&src, &card_play, &preview, &embed);
                    sender_play.emit(AppMsg::OpenWeb(preview_url.clone()));
                }
            });
            thumb.set_can_target(true);
            thumb.add_controller(click);
            pointer(&thumb);
            row.append(&thumb);
        } else {
            open_on_click(&card, Some(&preview.url), &sender);
            row.append(&thumb);
        }
        let details = embed_details(preview, embed);
        details.add_css_class("dn-embed-details");
        open_on_click(&details, Some(&preview.url), &sender);
        row.append(&details);
        card.append(&row);
        return card.upcast();
    }
    let details = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    details.add_css_class("dn-embed-details");
    details.append(&embed_details(preview, embed));
    open_on_click(&details, Some(&preview.url), &sender);
    card.append(&details);
    card.upcast()
}

fn play_embed(stage: &gtk::Overlay, src: &str, page_url: &str, sender: &Sender<AppMsg>) {
    #[cfg(target_os = "linux")]
    {
        let _ = page_url;
        let _ = sender;
        stage.set_child(Some(&embed_player(src)));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (stage, src);
        sender.emit(AppMsg::OpenWeb(page_url.to_owned()));
    }
}

/// In-place player for `embed.src` (YouTube, etc.) via WebKitGTK (Linux only).
#[cfg(target_os = "linux")]
fn embed_player(src: &str) -> gtk::Widget {
    use webkit6::prelude::*;

    let settings = webkit6::Settings::new();
    settings.set_enable_media(true);
    settings.set_enable_mediasource(true);
    settings.set_enable_media_capabilities(true);
    settings.set_media_playback_allows_inline(true);
    settings.set_media_playback_requires_user_gesture(false);
    // Chrome UA + HTTPS shell: YouTube Error 153 without a real Referer origin.
    settings.set_user_agent(Some(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/131.0.0.0 Safari/537.36",
    ));

    let webview = webkit6::WebView::new();
    webview.set_settings(&settings);
    webview.add_css_class("dn-embed-player");
    webview.set_hexpand(true);
    webview.set_vexpand(true);
    webview.set_halign(gtk::Align::Fill);
    webview.set_valign(gtk::Align::Fill);

    let src = html_attr_escape(src);
    let html = format!(
        "<!DOCTYPE html><html><head>\
         <meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta name=\"referrer\" content=\"strict-origin-when-cross-origin\">\
         <style>html,body{{margin:0;height:100%;background:#000;overflow:hidden}}\
         iframe{{border:0;width:100%;height:100%;display:block}}</style></head>\
         <body><iframe src=\"{src}\" \
         allow=\"accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture; web-share\" \
         allowfullscreen referrerpolicy=\"strict-origin-when-cross-origin\"></iframe></body></html>"
    );
    // App origin as base URI so the iframe request carries a Referer YouTube accepts.
    webview.load_html(&html, Some("https://dev-null.sh/"));
    webview.upcast()
}

fn youtube_video_id(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.trim_start_matches("www.");
    match host {
        "youtu.be" => parsed
            .path_segments()?
            .next()
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            if parsed.path().starts_with("/embed/")
                || parsed.path().starts_with("/shorts/")
                || parsed.path().starts_with("/live/")
            {
                return parsed
                    .path_segments()?
                    .nth(1)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }
            parsed
                .query_pairs()
                .find(|(key, _)| key == "v")
                .map(|(_, value)| value.into_owned())
                .filter(|id| !id.is_empty())
        }
        _ => None,
    }
}

fn youtube_embed_from_url(url: &str) -> Option<Embed> {
    let id = youtube_video_id(url)?;
    Some(Embed {
        provider: Some("YouTube".into()),
        kind: Some("video".into()),
        src: Some(format!(
            "https://www.youtube-nocookie.com/embed/{id}?autoplay=1"
        )),
        poster: Some(youtube_poster_url(&id)),
        aspect_ratio: Some("16 / 9".into()),
        height: None,
    })
}

fn youtube_poster_url(id: &str) -> String {
    // hq720 is 16:9; hqdefault is 4:3 with letterboxing that won't fill the card.
    format!("https://i.ytimg.com/vi/{id}/hq720.jpg")
}

fn prefer_youtube_poster(url: Option<&str>) -> Option<String> {
    let url = url?.trim();
    if url.is_empty() {
        return None;
    }
    let upgraded = url
        .strip_prefix("https://i.ytimg.com/vi/")
        .or_else(|| url.strip_prefix("http://i.ytimg.com/vi/"))
        .and_then(|rest| {
            let id = rest.split('/').next()?.trim();
            (!id.is_empty()).then(|| youtube_poster_url(id))
        });
    Some(upgraded.unwrap_or_else(|| url.to_owned()))
}

#[cfg(target_os = "linux")]
fn html_attr_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn embed_details(preview: &LinkPreview, embed: &Embed) -> gtk::Box {
    link_details(
        preview
            .site_name
            .as_deref()
            .or(embed.provider.as_deref())
            .unwrap_or(&hostname(&preview.url)),
        preview.title.as_deref(),
        None,
    )
}

fn play_poster(url: Option<&str>, fill: bool) -> gtk::Widget {
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("dn-embed-poster");
    overlay.set_overflow(gtk::Overflow::Hidden);
    // Let the parent stage receive clicks; keep the poster itself inert.
    overlay.set_can_target(false);
    if fill {
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_halign(gtk::Align::Fill);
        overlay.set_valign(gtk::Align::Fill);
        overlay.set_size_request(-1, 240);
    } else {
        overlay.set_size_request(80, 80);
        overlay.set_halign(gtk::Align::Start);
        overlay.set_valign(gtk::Align::Center);
        overlay.add_css_class("dn-embed-audio-thumb");
    }
    let pic = cover_picture();
    pic.add_css_class("dn-embed-poster-image");
    pic.set_can_target(false);
    pic.set_content_fit(gtk::ContentFit::Cover);
    pic.set_halign(gtk::Align::Fill);
    pic.set_valign(gtk::Align::Fill);
    pic.set_hexpand(true);
    pic.set_vexpand(true);
    images::bind_picture(&pic, url);
    overlay.set_child(Some(&pic));
    let play = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    play.add_css_class("dn-embed-play");
    play.set_halign(gtk::Align::Center);
    play.set_valign(gtk::Align::Center);
    play.set_can_target(false);
    let icon = gtk::Image::from_icon_name("dn-play-symbolic");
    icon.set_pixel_size(if fill { 28 } else { 22 });
    play.append(&icon);
    overlay.add_overlay(&play);
    overlay.upcast()
}

fn link_details(site: &str, title: Option<&str>, description: Option<&str>) -> gtk::Box {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.set_hexpand(true);
    col.set_valign(gtk::Align::Center);
    let site_l = gtk::Label::new(Some(site));
    site_l.add_css_class("dn-mono");
    site_l.add_css_class("dn-muted");
    site_l.set_xalign(0.0);
    site_l.set_ellipsize(pango::EllipsizeMode::End);
    col.append(&site_l);
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        let title_l = gtk::Label::new(Some(title));
        title_l.add_css_class("dn-link-title");
        title_l.set_xalign(0.0);
        title_l.set_wrap(true);
        title_l.set_ellipsize(pango::EllipsizeMode::End);
        title_l.set_lines(2);
        col.append(&title_l);
    }
    if let Some(description) = description.filter(|t| !t.is_empty()) {
        let desc = gtk::Label::new(Some(description));
        desc.add_css_class("dn-muted");
        desc.set_xalign(0.0);
        desc.set_wrap(true);
        desc.set_ellipsize(pango::EllipsizeMode::End);
        desc.set_lines(2);
        col.append(&desc);
    }
    col
}

fn hostname(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| url.to_owned())
}

fn parse_aspect(value: Option<&str>) -> Option<f32> {
    let value = value?;
    let mut parts = value.split('/');
    let width: f32 = parts.next()?.trim().parse().ok()?;
    let height: f32 = parts.next()?.trim().parse().ok()?;
    (height > 0.0).then_some(width / height)
}

pub fn fill_profile_hero(
    hero: &gtk::Box,
    profile: &Profile,
    me: Option<&CurrentUser>,
    follow_label: &str,
    tab: ProfileFeed,
    moderation_history: Option<&ModerationHistory>,
    sender: Sender<AppMsg>,
) {
    while let Some(child) = hero.first_child() {
        hero.remove(&child);
    }
    let user = &profile.user;
    let own = me.is_some_and(|current| current.username() == user.username);
    let dark = adw_is_dark();
    let lane_hex = lane_color(Some(user), dark);

    hero.add_css_class("dn-profile-hero");
    hero.set_hexpand(true);
    hero.set_overflow(gtk::Overflow::Hidden);

    let header = gtk::Box::new(gtk::Orientation::Vertical, 12);
    header.add_css_class("dn-profile-header");
    header.set_hexpand(true);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    top.set_valign(gtk::Align::Start);
    top.set_hexpand(true);
    top.append(&profile_picture(user));
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    top.append(&spacer);
    top.append(&profile_actions(
        own,
        user.is_live(),
        follow_label,
        me.is_some_and(CurrentUser::remotes_on),
        &user.username,
        sender.clone(),
    ));
    header.append(&top);

    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-title");
    shrink_label(&name);
    header.append(&name);
    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    handle_row.add_css_class("dn-profile-handle");
    handle_row.set_hexpand(true);
    handle_row.set_valign(gtk::Align::Center);
    let handle_id = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_id.set_hexpand(false);
    handle_id.set_valign(gtk::Align::Center);
    handle_id.append(&handle_dot(Some(user)));
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-handle");
    handle.set_ellipsize(pango::EllipsizeMode::End);
    handle.set_xalign(0.0);
    handle.set_hexpand(false);
    handle_id.append(&handle);
    if profile.follows_you {
        let chip = gtk::Label::new(Some("Follows you"));
        chip.add_css_class("dn-profile-chip");
        handle_id.append(&chip);
    }
    if profile.is_muting {
        let chip = gtk::Label::new(Some("Muted"));
        chip.add_css_class("dn-profile-chip");
        handle_id.append(&chip);
    }
    handle_row.append(&handle_id);
    if let Some(achievements) = &profile.achievements {
        let chip = gtk::Button::with_label(&achievements.label());
        chip.add_css_class("flat");
        chip.add_css_class("dn-achievements-chip");
        chip.add_css_class(&hex_tone_class(&lane_hex));
        chip.set_tooltip_text(Some("View achievements and Unix rank"));
        chip.set_halign(gtk::Align::Start);
        chip.set_valign(gtk::Align::Center);
        chip.set_hexpand(false);
        pointer(&chip);
        let inspect = sender.clone();
        chip.connect_clicked(move |_| inspect.emit(AppMsg::InspectAchievements));
        handle_row.append(&chip);
    }
    header.append(&handle_row);
    if let Some(bio) = user.bio.as_deref().filter(|s| !s.is_empty()) {
        let bio_l = gtk::Label::new(Some(bio));
        shrink_label(&bio_l);
        header.append(&bio_l);
    }
    header.append(&profile_meta(user, sender.clone()));
    header.append(&profile_counts(user, sender.clone()));
    if let Some(history) = moderation_history.filter(|_| own) {
        header.append(&moderation_history_trigger(history, sender.clone()));
    }
    if me.is_some_and(|current| current.pasteis_on()) {
        if let Some(received) = profile.pasteis_received {
            let pastel = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            pastel.append(&pastel_icon(20));
            let count = gtk::Label::new(Some(&received.to_string()));
            count.add_css_class("dn-mono");
            pastel.append(&count);
            let caption = gtk::Label::new(Some(&format!(
                "{} received",
                if received == 1 { "pastel" } else { "pastéis" }
            )));
            caption.add_css_class("dn-mono");
            caption.add_css_class("dn-muted");
            pastel.append(&caption);
            header.append(&pastel);
        }
    }
    hero.append(&header);

    hero.append(&activity_graph(
        &profile.activity,
        &lane_hex,
        sender.clone(),
    ));
    if profile.streaks.longest > 0 {
        hero.append(&streaks_row(&profile.streaks, &lane_hex));
    }
    if let Some(achievements) = &profile.achievements {
        hero.append(&achievements_shelf(achievements, &lane_hex, sender.clone()));
    }

    let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tabs.add_css_class("dn-tabs");
    tabs.add_css_class("dn-profile-tabs");
    tabs.set_hexpand(true);
    tabs.set_homogeneous(true);
    tabs.append(&profile_tab(
        "Commits",
        tab == ProfileFeed::Commits,
        ProfileFeed::Commits,
        sender.clone(),
    ));
    tabs.append(&profile_tab(
        "Replies",
        tab == ProfileFeed::Replies,
        ProfileFeed::Replies,
        sender.clone(),
    ));
    tabs.append(&profile_tab(
        "README",
        tab == ProfileFeed::Readme,
        ProfileFeed::Readme,
        sender,
    ));
    hero.append(&tabs);
}

pub fn fill_organization_hero(
    hero: &gtk::Box,
    organization: &Organization,
    signed_in: bool,
    tab: ProfileFeed,
    sender: Sender<AppMsg>,
) {
    while let Some(child) = hero.first_child() {
        hero.remove(&child);
    }
    hero.add_css_class("dn-profile-hero");
    hero.set_hexpand(true);
    hero.set_overflow(gtk::Overflow::Hidden);

    let header = gtk::Box::new(gtk::Orientation::Vertical, 12);
    header.add_css_class("dn-profile-header");
    header.set_hexpand(true);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    top.set_valign(gtk::Align::Start);
    top.set_hexpand(true);
    top.append(&org_avatar_widget(organization, 80, true));
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    top.append(&spacer);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_valign(gtk::Align::Start);
    actions.set_halign(gtk::Align::End);
    actions.append(&profile_share_menu(sender.clone()));
    if signed_in && organization.can_claim {
        let claim = gtk::Button::with_label("Claim");
        claim.add_css_class("suggested-action");
        pointer(&claim);
        let claim_sender = sender.clone();
        claim.connect_clicked(move |_| claim_sender.emit(AppMsg::ClaimOrganization));
        actions.append(&claim);
    }
    if let Some(url) = organization.settings_url.clone() {
        let settings = outline_button(Some("dn-settings-2-symbolic"), false, "Settings");
        let settings_sender = sender.clone();
        settings.connect_clicked(move |_| settings_sender.emit(AppMsg::OpenWeb(url.clone())));
        actions.append(&settings);
    }
    if signed_in {
        let follow_label = if organization.is_following {
            "Following"
        } else {
            "Follow"
        };
        let follow = gtk::Button::with_label(follow_label);
        follow.add_css_class("dn-follow-btn");
        pointer(&follow);
        if organization.is_following {
            follow.add_css_class("dn-outline-btn");
            follow.add_css_class("dn-unfollow");
            let hover = gtk::EventControllerMotion::new();
            let label = follow.clone();
            hover.connect_enter(move |_, _, _| label.set_label("Unfollow"));
            let label = follow.clone();
            hover.connect_leave(move |_| label.set_label("Following"));
            follow.add_controller(hover);
        } else {
            follow.add_css_class("suggested-action");
        }
        let follow_sender = sender.clone();
        follow.connect_clicked(move |_| follow_sender.emit(AppMsg::ToggleFollowCurrent));
        actions.append(&follow);
    }
    top.append(&actions);
    header.append(&top);

    let name = gtk::Label::new(Some(organization.display_name()));
    name.add_css_class("dn-title");
    shrink_label(&name);
    header.append(&name);

    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    handle_row.add_css_class("dn-profile-handle");
    let handle_id = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_id.append(&org_handle_dot(organization));
    let handle = gtk::Label::new(Some(&format!("@{}", organization.handle)));
    handle.add_css_class("dn-handle");
    handle.set_ellipsize(pango::EllipsizeMode::End);
    handle.set_xalign(0.0);
    handle_id.append(&handle);
    let kind = gtk::Label::new(Some("Organization"));
    kind.add_css_class("dn-org-chip");
    handle_id.append(&kind);
    handle_row.append(&handle_id);
    header.append(&handle_row);

    if let Some(bio) = organization.bio.as_deref().filter(|s| !s.is_empty()) {
        let bio_l = gtk::Label::new(Some(bio));
        shrink_label(&bio_l);
        header.append(&bio_l);
    }

    let meta = gtk::Box::new(gtk::Orientation::Vertical, 6);
    meta.add_css_class("dn-profile-meta");
    let about = meta_line();
    if let Some(location) = organization.location.as_deref().filter(|s| !s.is_empty()) {
        about.append(&meta_wrap_item("dn-map-pin-symbolic", location));
    }
    if let Some(website) = organization.website.as_deref().filter(|s| !s.is_empty()) {
        about.append(&meta_link(
            "dn-link-2-symbolic",
            strip_url_scheme(website),
            absolute_web_url(website),
            sender.clone(),
        ));
    }
    let github = organization.github_url();
    if !github.is_empty() {
        about.append(&meta_link(
            "dn-github-symbolic",
            format!("github.com/{}", organization.handle),
            github,
            sender.clone(),
        ));
    }
    if about.first_child().is_some() {
        meta.append(&about);
    }
    header.append(&meta);

    let counts = shrink_box(16);
    counts.add_css_class("dn-profile-counts");
    let followers = organization.followers_count.unwrap_or(0);
    counts.append(&profile_stat(
        followers,
        if followers == 1 {
            "follower"
        } else {
            "followers"
        },
        None::<fn() -> AppMsg>,
        sender.clone(),
    ));
    header.append(&counts);

    if !organization.admins.is_empty() {
        let admins = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let label = gtk::Label::new(Some("Admins"));
        label.add_css_class("dn-muted");
        label.set_xalign(0.0);
        admins.append(&label);
        for admin in &organization.admins {
            let row = gtk::Button::new();
            row.add_css_class("flat");
            row.set_halign(gtk::Align::Start);
            pointer(&row);
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            inner.append(&avatar_widget(Some(admin), 24, false));
            let handle = gtk::Label::new(Some(&format!("@{}", admin.username)));
            handle.add_css_class("dn-handle");
            inner.append(&handle);
            row.set_child(Some(&inner));
            let username = admin.username.clone();
            let open = sender.clone();
            row.connect_clicked(move |_| open.emit(AppMsg::OpenProfile(username.clone())));
            admins.append(&row);
        }
        header.append(&admins);
    }

    hero.append(&header);

    let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tabs.add_css_class("dn-tabs");
    tabs.add_css_class("dn-profile-tabs");
    tabs.set_hexpand(true);
    tabs.set_homogeneous(true);
    tabs.append(&profile_tab(
        "Commits",
        tab == ProfileFeed::Commits,
        ProfileFeed::Commits,
        sender.clone(),
    ));
    tabs.append(&profile_tab(
        "Mentions",
        tab == ProfileFeed::Mentions,
        ProfileFeed::Mentions,
        sender,
    ));
    hero.append(&tabs);
}

fn org_handle_dot(organization: &Organization) -> gtk::DrawingArea {
    let hex = organization
        .lane
        .as_ref()
        .map(|lane| lane.css_color(adw_is_dark()))
        .unwrap_or_else(|| Lane::Palette(0).css_color(adw_is_dark()));
    lane_dot_hex(&hex)
}

fn lane_dot_hex(hex: &str) -> gtk::DrawingArea {
    let dot = gtk::DrawingArea::new();
    dot.set_content_width(8);
    dot.set_content_height(8);
    dot.set_valign(gtk::Align::Center);
    let (lr, lg, lb) = rgb(hex);
    dot.set_draw_func(move |_, cairo, width, height| {
        cairo.set_source_rgb(lr, lg, lb);
        cairo.arc(
            f64::from(width) / 2.0,
            f64::from(height) / 2.0,
            4.0,
            0.0,
            std::f64::consts::TAU,
        );
        let _ = cairo.fill();
    });
    dot
}

fn profile_share_menu(sender: Sender<AppMsg>) -> gtk::MenuButton {
    let btn = gtk::MenuButton::new();
    btn.add_css_class("dn-outline-btn");
    btn.add_css_class("dn-icon-btn");
    btn.set_icon_name("dn-share-2-symbolic");
    btn.set_tooltip_text(Some("Share profile"));
    btn.set_always_show_arrow(false);
    pointer(&btn);
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let link = gtk::Button::with_label("Copy link");
    link.add_css_class("flat");
    pointer(&link);
    let pop = popover.clone();
    let share = sender.clone();
    link.connect_clicked(move |_| {
        share.emit(AppMsg::ShareProfile);
        pop.popdown();
    });
    list.append(&link);
    let id = gtk::Button::with_label("Copy ID");
    id.add_css_class("flat");
    pointer(&id);
    let pop = popover.clone();
    id.connect_clicked(move |_| {
        sender.emit(AppMsg::CopyProfileId);
        pop.popdown();
    });
    list.append(&id);
    popover.set_child(Some(&list));
    btn.set_popover(Some(&popover));
    btn
}

fn profile_actions(
    own: bool,
    live: bool,
    follow_label: &str,
    remotes: bool,
    username: &str,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_valign(gtk::Align::Start);
    actions.set_halign(gtk::Align::End);

    actions.append(&profile_share_menu(sender.clone()));

    if own {
        actions.append(&profile_live_button(live, sender.clone()));
        actions.append(&edit_profile_menu(sender.clone()));
    } else {
        if remotes {
            let remote = outline_button(Some("dn-messages-square-symbolic"), false, "Remote");
            let remote_sender = sender.clone();
            let remote_name = username.to_owned();
            remote.connect_clicked(move |_| {
                remote_sender.emit(AppMsg::StartRemote(remote_name.clone()))
            });
            actions.append(&remote);
        }
        if !follow_label.is_empty() {
            let following = follow_label == "Following" || follow_label == "Unfollow";
            let follow =
                gtk::Button::with_label(if following { "Following" } else { follow_label });
            follow.add_css_class("dn-follow-btn");
            pointer(&follow);
            if following {
                follow.add_css_class("dn-outline-btn");
                follow.add_css_class("dn-unfollow");
                let hover = gtk::EventControllerMotion::new();
                let label = follow.clone();
                hover.connect_enter(move |_, _, _| label.set_label("Unfollow"));
                let label = follow.clone();
                hover.connect_leave(move |_| label.set_label("Following"));
                follow.add_controller(hover);
            } else {
                follow.add_css_class("suggested-action");
            }
            let follow_sender = sender.clone();
            follow.connect_clicked(move |_| follow_sender.emit(AppMsg::ToggleFollowCurrent));
            actions.append(&follow);
        }
    }
    actions
}

fn profile_live_button(live: bool, sender: Sender<AppMsg>) -> gtk::Button {
    let (icon, label) = if live {
        ("dn-radio-off-symbolic", "End stream")
    } else {
        ("dn-radio-symbolic", "Go live")
    };
    let btn = outline_icon_button(icon, label);
    btn.connect_clicked(move |_| sender.emit(AppMsg::GoLive));
    btn
}

fn edit_profile_menu(sender: Sender<AppMsg>) -> gtk::MenuButton {
    let edit = gtk::MenuButton::new();
    edit.add_css_class("dn-outline-btn");
    edit.set_label("Edit profile");
    edit.set_always_show_arrow(true);
    pointer(&edit);

    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list.set_margin_top(4);
    list.set_margin_bottom(4);
    list.set_margin_start(4);
    list.set_margin_end(4);
    list.append(&user_menu_item(
        "dn-github-symbolic",
        "Edit on GitHub",
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::EditOnGitHub)
        },
        &popover,
    ));
    list.append(&user_menu_item(
        "dn-refresh-cw-symbolic",
        "Sync from GitHub",
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::SyncProfile)
        },
        &popover,
    ));
    popover.set_child(Some(&list));
    edit.set_popover(Some(&popover));
    edit
}

fn outline_icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("dn-outline-btn");
    btn.add_css_class("dn-icon-btn");
    btn.set_tooltip_text(Some(tooltip));
    btn.set_icon_name(icon);
    pointer(&btn);
    btn
}

fn outline_button(icon: Option<&str>, icon_after: bool, label: &str) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("dn-outline-btn");
    pointer(&btn);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_halign(gtk::Align::Center);
    let text = gtk::Label::new(Some(label));
    if let Some(name) = icon {
        if icon_after {
            row.append(&text);
            row.append(&named_icon(name, 16));
        } else {
            row.append(&named_icon(name, 16));
            row.append(&text);
        }
    } else {
        row.append(&text);
    }
    btn.set_child(Some(&row));
    btn
}

fn action_button(
    icon: Option<&str>,
    label: &str,
    suggested: bool,
    on_click: impl Fn() + 'static,
) -> gtk::Button {
    let classes: &[&str] = if suggested {
        &["suggested-action"]
    } else {
        &[]
    };
    let button = icon_button(icon, false, label, 16, classes);
    button.connect_clicked(move |_| on_click());
    button
}

fn icon_only_button(icon: &str, tooltip: &str, suggested: bool) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-icon-btn");
    if suggested {
        btn.add_css_class("suggested-action");
    }
    btn.set_tooltip_text(Some(tooltip));
    btn.set_icon_name(icon);
    pointer(&btn);
    btn
}

fn profile_tab(label: &str, active: bool, tab: ProfileFeed, sender: Sender<AppMsg>) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    pointer(&button);
    button.set_hexpand(true);
    button.set_halign(gtk::Align::Fill);
    button.set_css_classes(if active {
        &["flat", "dn-tab", "active"]
    } else {
        &["flat", "dn-tab", "inactive"]
    });
    button.connect_clicked(move |_| sender.emit(AppMsg::ProfileTab(tab)));
    button
}

fn shrink_box(spacing: i32) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, spacing);
    row.set_hexpand(true);
    row.add_css_class("dn-shrink");
    row
}

fn shrink_label(label: &gtk::Label) {
    label.set_wrap(true);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_hexpand(true);
    label.set_xalign(0.0);
    label.set_width_chars(1);
}

fn ellipsize_label(label: &gtk::Label) {
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_hexpand(true);
    label.set_xalign(0.0);
    label.set_width_chars(1);
}

fn profile_meta(user: &User, sender: Sender<AppMsg>) -> gtk::Box {
    let meta = gtk::Box::new(gtk::Orientation::Vertical, 6);
    meta.add_css_class("dn-profile-meta");
    meta.set_hexpand(true);
    let about = meta_line();
    if let Some(company) = user.company.as_deref().filter(|s| !s.is_empty()) {
        about.append(&meta_wrap_item("dn-building-2-symbolic", company));
    }
    if let Some(location) = user.location.as_deref().filter(|s| !s.is_empty()) {
        about.append(&meta_wrap_item("dn-map-pin-symbolic", location));
    }
    if let Some(website) = user.website.as_deref().filter(|s| !s.is_empty()) {
        about.append(&meta_link(
            "dn-link-2-symbolic",
            strip_url_scheme(website),
            absolute_web_url(website),
            sender.clone(),
        ));
    }
    if about.first_child().is_some() {
        meta.append(&about);
    }
    let links = meta_line();
    if let Some((href, label)) = github_profile_link(user) {
        links.append(&meta_link(
            "dn-github-symbolic",
            label,
            href,
            sender.clone(),
        ));
    }
    if user.has_sponsors_listing.unwrap_or(false) {
        links.append(&meta_link(
            "dn-heart-symbolic",
            "Sponsor on GitHub",
            format!("https://github.com/sponsors/{}", user.username),
            sender,
        ));
    }
    if let Some(created) = user.created_at {
        links.append(&meta_item(
            "dn-calendar-days-symbolic",
            &format!("Joined {}", created.format("%B %Y")),
        ));
    }
    if links.first_child().is_some() {
        meta.append(&links);
    }
    meta
}

fn meta_line() -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    row.set_hexpand(true);
    row.add_css_class("dn-profile-meta-line");
    row
}

fn github_profile_link(user: &User) -> Option<(String, String)> {
    if let Some(url) = user.github_url.as_deref().filter(|s| !s.is_empty()) {
        return Some((absolute_web_url(url), strip_url_scheme(url).to_owned()));
    }
    if user.has_github_account == Some(false) {
        return None;
    }
    Some((
        format!("https://github.com/{}", user.username),
        format!("github.com/{}", user.username),
    ))
}

fn strip_url_scheme(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
}

fn absolute_web_url(url: &str) -> String {
    let url = url.trim();
    if url.starts_with("https://") || url.starts_with("http://") {
        url.to_owned()
    } else {
        format!("https://{url}")
    }
}

fn meta_item(icon: &str, text: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_hexpand(false);
    row.set_halign(gtk::Align::Start);
    let image = named_icon(icon, 16);
    image.add_css_class("dn-muted");
    row.append(&image);
    let label = muted_label(text);
    row.append(&label);
    row
}

fn meta_wrap_item(icon: &str, text: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_hexpand(true);
    row.set_halign(gtk::Align::Fill);
    let image = named_icon(icon, 16);
    image.add_css_class("dn-muted");
    image.set_valign(gtk::Align::Start);
    row.append(&image);
    let label = gtk::Label::new(Some(text));
    label.add_css_class("dn-muted");
    label.add_css_class("dn-mono");
    label.set_wrap(true);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.append(&label);
    row
}

fn meta_link(
    icon: &str,
    text: impl AsRef<str>,
    url: String,
    sender: Sender<AppMsg>,
) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-profile-link");
    pointer(&btn);
    btn.set_tooltip_text(Some(&url));
    btn.set_halign(gtk::Align::Start);
    btn.set_valign(gtk::Align::Center);
    btn.set_hexpand(false);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let image = named_icon(icon, 16);
    image.add_css_class("dn-muted");
    row.append(&image);
    let label = gtk::Label::new(Some(text.as_ref()));
    label.add_css_class("dn-mono");
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_xalign(0.0);
    row.append(&label);
    btn.set_child(Some(&row));
    btn.connect_clicked(move |_| sender.emit(AppMsg::OpenWeb(url.clone())));
    btn
}

fn profile_counts(user: &User, sender: Sender<AppMsg>) -> gtk::Box {
    let row = shrink_box(16);
    row.add_css_class("dn-profile-counts");
    let username = user.username.clone();
    let commits = user.commits_count.unwrap_or(0);
    let following = user.following_count.unwrap_or(0);
    let followers = user.followers_count.unwrap_or(0);
    row.append(&profile_stat(
        commits,
        if commits == 1 { "commit" } else { "commits" },
        Some(|| AppMsg::ProfileTab(ProfileFeed::Commits)),
        sender.clone(),
    ));
    row.append(&profile_stat(
        following,
        "following",
        Some({
            let handle = username.clone();
            move || AppMsg::OpenConnections {
                handle: handle.clone(),
                kind: ConnectionsKind::Following,
            }
        }),
        sender.clone(),
    ));
    row.append(&profile_stat(
        followers,
        if followers == 1 {
            "follower"
        } else {
            "followers"
        },
        Some({
            let handle = username.clone();
            move || AppMsg::OpenConnections {
                handle: handle.clone(),
                kind: ConnectionsKind::Followers,
            }
        }),
        sender,
    ));
    row
}

fn profile_stat(
    count: i64,
    label: &str,
    on_click: Option<impl Fn() -> AppMsg + 'static>,
    sender: Sender<AppMsg>,
) -> gtk::Widget {
    let n = gtk::Label::new(Some(&count.to_string()));
    n.add_css_class("dn-stat-count");
    n.add_css_class("dn-mono");
    let word = gtk::Label::new(Some(label));
    word.add_css_class("dn-stat-label");
    word.add_css_class("dn-muted");
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    inner.append(&n);
    inner.append(&word);
    let Some(on_click) = on_click else {
        return inner.upcast();
    };
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-profile-stat");
    pointer(&btn);
    btn.set_child(Some(&inner));
    btn.connect_clicked(move |_| sender.emit(on_click()));
    btn.upcast()
}

fn muted_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("dn-muted");
    label.add_css_class("dn-mono");
    ellipsize_label(&label);
    label
}

pub fn lane_picker(
    me: Option<&CurrentUser>,
    draft: Option<Option<Lane>>,
    save_button: bool,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let dark = adw_is_dark();
    let automatic = automatic_lane(me);
    let saved = me.and_then(|user| user.preferred_lane.clone());
    let selected = draft.clone().unwrap_or_else(|| saved.clone());
    let preview_lane = selected.clone().unwrap_or_else(|| automatic.clone());
    let preview_hex = preview_lane.css_color(dark);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 20);
    body.append(&lane_preview(me, &preview_hex));

    let options = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    options.add_css_class("dn-lane-picker");
    options.set_hexpand(true);
    let auto_hex = automatic.css_color(dark);
    options.append(&lane_option(
        "Auto",
        Some(&format!(
            "Automatic ({})",
            lane_name(match automatic {
                Lane::Palette(i) => i,
                Lane::Custom(_) => 0,
            })
            .to_lowercase()
        )),
        &auto_hex,
        true,
        selected.is_none(),
        {
            let sender = sender.clone();
            move || {
                if save_button {
                    sender.emit(AppMsg::DraftLane(None));
                } else {
                    sender.emit(AppMsg::SetLane(None));
                }
            }
        },
    ));
    let names = ["Orange", "Green", "Violet", "Teal", "Rose", "Ochre"];
    for (index, name) in names.iter().enumerate() {
        let palette = index as u8;
        let hex = Lane::Palette(palette).css_color(dark);
        let active = matches!(selected, Some(Lane::Palette(i)) if i == palette);
        options.append(&lane_option(name, None, &hex, false, active, {
            let sender = sender.clone();
            move || {
                if save_button {
                    sender.emit(AppMsg::DraftLane(Some(Lane::Palette(palette))));
                } else {
                    sender.emit(AppMsg::SetLane(Some(Lane::Palette(palette))));
                }
            }
        }));
    }
    let custom_hex = match &selected {
        Some(Lane::Custom(hex)) => Some(hex.clone()),
        _ => None,
    };
    options.append(&custom_lane_option(
        custom_hex.as_deref(),
        matches!(selected, Some(Lane::Custom(_))),
        save_button,
        sender.clone(),
    ));
    body.append(&options);

    if save_button {
        let save = gtk::Button::with_label("Save color");
        save.add_css_class("suggested-action");
        save.set_halign(gtk::Align::Start);
        pointer(&save);
        save.set_sensitive(draft.is_some() && draft.as_ref() != Some(&saved));
        let to_save = selected.clone();
        save.connect_clicked(move |_| sender.emit(AppMsg::SetLane(to_save.clone())));
        body.append(&save);
    }
    body
}

fn automatic_lane(me: Option<&CurrentUser>) -> Lane {
    me.and_then(|user| user.automatic_lane)
        .map(Lane::Palette)
        .or_else(|| me.and_then(|user| user.user.lane.clone()))
        .unwrap_or(Lane::Palette(0))
}

fn lane_name(index: u8) -> &'static str {
    ["Orange", "Green", "Violet", "Teal", "Rose", "Ochre"][(index as usize) % 6]
}

fn lane_preview(me: Option<&CurrentUser>, hex: &str) -> gtk::Box {
    let preview = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    preview.add_css_class("dn-lane-preview");
    preview.set_overflow(gtk::Overflow::Hidden);
    let overlay = gtk::Overlay::new();
    overlay.set_size_request(RAIL_WIDTH, 64);
    overlay.set_hexpand(false);
    overlay.set_child(Some(&rail(
        hex,
        Some(hex),
        RailKind::Commit {
            incoming: true,
            terminator: false,
            dashed_in: false,
            reply_tail: false,
        },
    )));
    let avatar = avatar_widget(me.map(|user| &user.user), 40, false);
    avatar.set_halign(gtk::Align::Center);
    avatar.set_valign(gtk::Align::Start);
    avatar.set_margin_top(staged_avatar_top());
    overlay.add_overlay(&avatar);
    preview.append(&overlay);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    copy.set_valign(gtk::Align::Center);
    copy.set_hexpand(true);
    copy.set_margin_end(16);
    let name = gtk::Label::new(Some(
        me.map(|user| user.user.display_name()).unwrap_or("You"),
    ));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    copy.append(&name);
    let handle = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle.append(&color_dot(hex));
    let at = gtk::Label::new(Some(&format!(
        "@{}",
        me.map(|user| user.username()).unwrap_or("you")
    )));
    at.add_css_class("dn-handle");
    at.set_xalign(0.0);
    at.set_ellipsize(pango::EllipsizeMode::End);
    handle.append(&at);
    copy.append(&handle);
    preview.append(&copy);
    preview
}

fn color_dot(hex: &str) -> gtk::DrawingArea {
    let (r, g, b) = rgb(hex);
    let area = gtk::DrawingArea::new();
    area.set_content_width(8);
    area.set_content_height(8);
    area.set_size_request(8, 8);
    area.set_valign(gtk::Align::Center);
    area.set_draw_func(move |_, cairo, width, height| {
        cairo.set_source_rgb(r, g, b);
        cairo.arc(
            f64::from(width) / 2.0,
            f64::from(height) / 2.0,
            4.0,
            0.0,
            std::f64::consts::TAU,
        );
        cairo.fill().ok();
    });
    area
}

fn lane_option(
    label: &str,
    aria: Option<&str>,
    hex: &str,
    automatic: bool,
    active: bool,
    on_pick: impl Fn() + 'static,
) -> gtk::Button {
    let btn = gtk::Button::new();
    pointer(&btn);
    btn.add_css_class("flat");
    btn.add_css_class("dn-lane-option");
    if active {
        btn.add_css_class("active");
    }
    btn.set_tooltip_text(aria.or(Some(label)));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 6);
    col.set_halign(gtk::Align::Center);
    col.append(&lane_swatch(hex, automatic, active));
    let text = gtk::Label::new(Some(label));
    text.add_css_class("dn-lane-option-label");
    if active {
        text.add_css_class("active");
    }
    col.append(&text);
    btn.set_child(Some(&col));
    btn.connect_clicked(move |_| on_pick());
    btn
}

fn lane_swatch(hex: &str, automatic: bool, active: bool) -> gtk::DrawingArea {
    let (r, g, b) = rgb(hex);
    let area = gtk::DrawingArea::new();
    area.set_content_width(38);
    area.set_content_height(38);
    area.set_size_request(38, 38);
    area.set_draw_func(move |_, cairo, width, height| {
        let cx = f64::from(width) / 2.0;
        let cy = f64::from(height) / 2.0;
        cairo.set_source_rgb(r, g, b);
        if automatic {
            cairo.set_line_width(2.0);
            cairo.set_dash(&[3.0, 3.0], 0.0);
            cairo.arc(cx, cy, 13.0, 0.0, std::f64::consts::TAU);
            cairo.stroke().ok();
            cairo.set_dash(&[], 0.0);
            cairo.arc(cx, cy, 5.0, 0.0, std::f64::consts::TAU);
            cairo.fill().ok();
        } else {
            cairo.arc(cx, cy, 14.0, 0.0, std::f64::consts::TAU);
            cairo.fill().ok();
        }
        if active {
            cairo.set_line_width(2.0);
            cairo.arc(cx, cy, 17.0, 0.0, std::f64::consts::TAU);
            cairo.stroke().ok();
        }
    });
    area
}

fn custom_lane_option(
    hex: Option<&str>,
    active: bool,
    save_button: bool,
    sender: Sender<AppMsg>,
) -> gtk::Button {
    let btn = gtk::Button::new();
    pointer(&btn);
    btn.add_css_class("flat");
    btn.add_css_class("dn-lane-option");
    if active {
        btn.add_css_class("active");
    }
    let tooltip = match hex {
        Some(color) => format!("Custom color ({color})"),
        None => "Custom color".into(),
    };
    btn.set_tooltip_text(Some(&tooltip));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 6);
    col.set_halign(gtk::Align::Center);
    let swatch = gtk::DrawingArea::new();
    swatch.set_content_width(38);
    swatch.set_content_height(38);
    swatch.set_size_request(38, 38);
    let custom = hex.map(str::to_owned);
    swatch.set_draw_func(move |_, cairo, width, height| {
        let cx = f64::from(width) / 2.0;
        let cy = f64::from(height) / 2.0;
        if let Some(color) = &custom {
            let (r, g, b) = rgb(color);
            cairo.set_source_rgb(r, g, b);
            cairo.arc(cx, cy, 14.0, 0.0, std::f64::consts::TAU);
            cairo.fill().ok();
            if active {
                cairo.set_line_width(2.0);
                cairo.arc(cx, cy, 17.0, 0.0, std::f64::consts::TAU);
                cairo.stroke().ok();
            }
        } else {
            draw_rainbow_swatch(cairo, cx, cy, 14.0);
        }
    });
    col.append(&swatch);
    let text = gtk::Label::new(Some("Custom"));
    text.add_css_class("dn-lane-option-label");
    if active {
        text.add_css_class("active");
    }
    col.append(&text);
    btn.set_child(Some(&col));
    let initial = hex.map(str::to_owned);
    btn.connect_clicked(move |_| {
        let dialog = gtk::ColorDialog::new();
        dialog.set_with_alpha(false);
        let current = initial
            .as_deref()
            .and_then(|value| gtk::gdk::RGBA::parse(value).ok())
            .unwrap_or(gtk::gdk::RGBA::BLACK);
        let sender = sender.clone();
        dialog.choose_rgba(
            toplevel().as_ref(),
            Some(&current),
            None::<&gtk::gio::Cancellable>,
            move |result| {
                if let Ok(rgba) = result {
                    let lane = Some(Lane::Custom(rgba_to_hex(rgba)));
                    if save_button {
                        sender.emit(AppMsg::DraftLane(lane));
                    } else {
                        sender.emit(AppMsg::SetLane(lane));
                    }
                }
            },
        );
    });
    btn
}

fn draw_rainbow_swatch(cairo: &gtk::cairo::Context, cx: f64, cy: f64, radius: f64) {
    let stops = [
        (1.00, 0.24, 0.24),
        (0.99, 0.49, 0.08),
        (0.99, 0.77, 0.10),
        (0.32, 0.81, 0.40),
        (0.13, 0.72, 0.81),
        (0.30, 0.43, 0.96),
        (0.68, 0.24, 0.79),
        (1.00, 0.24, 0.24),
    ];
    let slice = std::f64::consts::TAU / (stops.len() - 1) as f64;
    for (index, window) in stops.windows(2).enumerate() {
        let start = f64::from(index as u32) * slice - std::f64::consts::FRAC_PI_2;
        cairo.set_source_rgb(window[0].0, window[0].1, window[0].2);
        cairo.move_to(cx, cy);
        cairo.arc(cx, cy, radius, start, start + slice);
        cairo.close_path();
        cairo.fill().ok();
    }
}

fn rgba_to_hex(rgba: gtk::gdk::RGBA) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        (rgba.red() * 255.0).round() as u8,
        (rgba.green() * 255.0).round() as u8,
        (rgba.blue() * 255.0).round() as u8,
    )
}

pub struct SettingsCtx<'a> {
    pub me: Option<&'a CurrentUser>,
    pub tab: SettingsTab,
    pub theme: Theme,
    pub show_who_to_follow: bool,
    pub highlight_on_hover: bool,
    pub muted: &'a [User],
    pub blocked: &'a [User],
    pub draft_lane: Option<Option<Lane>>,
    pub device_name: String,
    pub fingerprint: Option<String>,
    pub automatic_translation: bool,
    pub translation_language: Option<String>,
    pub translation_languages: &'a [TranslationLanguage],
    pub event_theme: EventThemeChoice,
    pub sender: Sender<AppMsg>,
}

pub fn settings_panel(ctx: SettingsCtx<'_>) -> gtk::Box {
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
    panel.add_css_class("dn-settings");
    match ctx.tab {
        SettingsTab::Profile => fill_profile_settings(&panel, ctx),
        SettingsTab::Appearance => fill_appearance_settings(&panel, ctx),
        SettingsTab::Terminal => fill_terminal_settings(&panel, ctx.sender),
        SettingsTab::Safety => fill_safety_settings(&panel, ctx),
        SettingsTab::Devices => fill_devices_settings(&panel, ctx),
    }
    panel
}

pub fn save_export(bytes: Vec<u8>, sender: Sender<AppMsg>) {
    let dialog = gtk::FileDialog::new();
    dialog.set_initial_name(Some(&format!(
        "devnull-export-{}.json",
        Local::now().format("%Y-%m-%d-%H%M%S")
    )));
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("JSON"));
    filter.add_mime_type("application/json");
    let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    dialog.set_filters(Some(&filters));
    dialog.save(
        toplevel().as_ref(),
        None::<&gtk::gio::Cancellable>,
        move |result| {
            let Ok(file) = result else {
                return;
            };
            match file.replace_contents(
                &bytes,
                None,
                false,
                gtk::gio::FileCreateFlags::REPLACE_DESTINATION,
                None::<&gtk::gio::Cancellable>,
            ) {
                Ok(_) => sender.emit(AppMsg::Toast("Export saved.".into())),
                Err(_) => sender.emit(AppMsg::Toast("fatal: could not write the export".into())),
            }
        },
    );
}

pub fn confirm_delete_commit(id: String, sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some("Delete this commit?"),
        Some("Replies stay. You can undo for 30 seconds after deleting."),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("delete", "Delete");
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "delete" {
            sender.emit(AppMsg::DeleteCommit(id.clone()));
        }
    });
    dialog.present(toplevel().as_ref());
}

pub fn confirm_share_commit(username: String, commit_id: String, sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Send commit to @{username}?")),
        Some("Send a link to this commit in Remotes."),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("send", "Send");
    dialog.set_response_appearance("send", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("send"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "send" {
            sender.emit(AppMsg::ConfirmShareCommit {
                username: username.clone(),
                commit_id: commit_id.clone(),
            });
        }
    });
    dialog.present(toplevel().as_ref());
}

pub fn confirm_delete_account(sender: Sender<AppMsg>) {
    let dialog = adw::AlertDialog::new(
        Some("Delete your account?"),
        Some(
            "Your profile, commits, replies, and follows go to /dev/null, along with every reply others left under your commits. Replies under your replies stay, under a [deleted] tombstone. This can't be undone. You can sign in with GitHub again later, but you'll start from zero.",
        ),
    );
    dialog.add_response("cancel", "Keep my account");
    dialog.add_response("delete", "Delete account");
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "delete" {
            sender.emit(AppMsg::ConfirmDeleteAccount);
        }
    });
    dialog.present(toplevel().as_ref());
}

fn fill_profile_settings(panel: &gtk::Box, ctx: SettingsCtx<'_>) {
    let me = ctx.me;
    let sender = ctx.sender;
    let profile = gtk::Box::new(gtk::Orientation::Vertical, 20);
    profile.append(&github_profile(me));
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.add_css_class("dn-settings-actions");
    actions.set_hexpand(true);
    actions.append(&action_button(
        Some("dn-arrow-up-right-symbolic"),
        "Edit on GitHub",
        false,
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::EditOnGitHub)
        },
    ));
    actions.append(&action_button(
        Some("dn-refresh-cw-symbolic"),
        "Sync from GitHub",
        false,
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::SyncProfile)
        },
    ));
    actions.append(&action_button(None, "View profile", false, {
        let sender = sender.clone();
        move || sender.emit(AppMsg::OpenMe)
    }));
    profile.append(&actions);
    let synced = gtk::Label::new(Some(&synced_label(me)));
    synced.add_css_class("dn-muted");
    synced.set_xalign(0.0);
    synced.set_wrap(true);
    profile.append(&synced);
    panel.append(&settings_section(
        "Profile information",
        "Mirrored from GitHub when you sign in. To change any of it, change it on GitHub, then sync it here.",
        &profile,
    ));

    panel.append(&settings_section(
        "Color",
        "Your lane on the graph: the rail and nodes beside your commits, the ring around your avatar, and the dot before your handle. Automatic picks one from your account id.",
        &lane_picker(me, ctx.draft_lane.clone(), true, sender.clone()),
    ));
    panel.append(&timezone_picker(me, sender.clone()));
    panel.append(&translation_settings(
        ctx.automatic_translation,
        ctx.translation_language.clone(),
        ctx.translation_languages,
        sender.clone(),
    ));
    let pastel_reset = pastel_reset_clock(me.and_then(CurrentUser::timezone));
    let pastel_copy = format!(
        "A little appreciation, fresh daily. Get 10 pastéis to give to other people’s commits, one per click. Your allowance resets at {pastel_reset}.\n\nWhen off, all pastéis controls and counters are hidden. You still receive pastéis from others."
    );
    panel.append(&toggle_setting(
        "Pastéis mode",
        &pastel_copy,
        me.is_some_and(CurrentUser::pasteis_on),
        {
            let sender = sender.clone();
            move |on| sender.emit(AppMsg::SetPasteis(on))
        },
    ));
    panel.append(&toggle_setting(
        "Remotes",
        "One-to-one messages with other developers. People you follow can push to you, and you can push to people who follow you. Whether you share pulls (read receipts) is up to you, from Remotes.\n\nWhen off, nobody can message you and Remotes is hidden. Your conversations are kept for when you turn it back on.",
        me.is_some_and(CurrentUser::remotes_on),
        {
            let sender = sender.clone();
            move |on| sender.emit(AppMsg::SetRemotes(on))
        },
    ));
    if let Some(user) = me {
        panel.append(&activity_graph_embed(user, sender.clone()));
    }
    let export = gtk::Box::new(gtk::Orientation::Vertical, 12);
    export.append(&action_button(
        Some("dn-download-symbolic"),
        "Download JSON",
        false,
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::ExportData)
        },
    ));
    panel.append(&settings_section(
        "Export your data",
        "Download everything we store about you: your profile, commits and replies (including pending, rejected, and deleted ones), stars, saved commits, follows, mutes, blocks, the messages you sent, notifications, SSH key fingerprints, and active sessions. Other people's replies are excluded. Your export is a JSON file. Your profile is still managed on GitHub.",
        &export,
    ));
    let delete = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let danger = action_button(None, "Delete account", false, move || {
        sender.emit(AppMsg::DeleteAccount)
    });
    danger.add_css_class("dn-danger");
    delete.append(&danger);
    panel.append(&settings_section(
        "Delete account",
        "Removes your /dev/null account, every commit and reply you've made, and everyone you follow. Replies others left under your commits go too. Replies under your replies stay, hanging off a [deleted] tombstone. Your GitHub account is not touched.",
        &delete,
    ));
}

fn fill_appearance_settings(panel: &gtk::Box, ctx: SettingsCtx<'_>) {
    let sender = ctx.sender;
    let theme = ctx.theme;
    let show = ctx.show_who_to_follow;
    let highlight = ctx.highlight_on_hover;
    panel.append(&settings_section(
        "Theme",
        "System follows your operating system, light by day and dark by night if that's how you have it set.",
        &segmented(
            &[
                ("Light", "dn-sun-symbolic", Theme::Light as u8),
                ("Dark", "dn-moon-symbolic", Theme::Dark as u8),
                ("System", "dn-monitor-symbolic", Theme::System as u8),
            ],
            theme as u8,
            {
                let sender = sender.clone();
                move |value| {
                    let theme = match value {
                        1 => Theme::Dark,
                        2 => Theme::System,
                        _ => Theme::Light,
                    };
                    sender.emit(AppMsg::SetTheme(theme));
                }
            },
        ),
    ));
    panel.append(&settings_section(
        "Who to follow",
        "Three people you might want to follow, in the right column, or in your log on smaller screens.",
        &segmented(
            &[
                ("Show", "dn-eye-symbolic", 1),
                ("Hide", "dn-eye-off-symbolic", 0),
            ],
            u8::from(show),
            {
                let sender = sender.clone();
                move |value| sender.emit(AppMsg::SetWhoToFollow(value == 1))
            },
        ),
    ));
    panel.append(&settings_section(
        "Highlight on hover",
        "Hovering a commit dims the rest of the log. Hovering a name or avatar keeps that author's lane at full strength.",
        &segmented(
            &[
                ("On", "dn-sparkles-symbolic", 1),
                ("Off", "dn-eye-off-symbolic", 0),
            ],
            u8::from(highlight),
            {
                let sender = sender.clone();
                move |value| sender.emit(AppMsg::SetHighlightOnHover(value == 1))
            },
        ),
    ));
    panel.append(&settings_section(
        "Event theme",
        "Auto dresses the app for Halloween, Christmas, and New Year, from two days before the day to the day after, in this computer's timezone. Default keeps the usual colors.",
        &event_theme_picker(ctx.event_theme, sender),
    ));
}

fn event_theme_picker(current: EventThemeChoice, sender: Sender<AppMsg>) -> gtk::DropDown {
    let dropdown =
        gtk::DropDown::from_strings(&["Auto", "Default", "Halloween", "Christmas", "New Year"]);
    dropdown.set_selected(current.index());
    dropdown.connect_selected_notify(move |dropdown| {
        let choice = EventThemeChoice::from_index(dropdown.selected());
        if choice != current {
            sender.emit(AppMsg::SetEventTheme(choice));
        }
    });
    dropdown
}

fn fill_terminal_settings(panel: &gtk::Box, sender: Sender<AppMsg>) {
    let base = devnull_api::default_base_url();
    let commands = gtk::Box::new(gtk::Orientation::Vertical, 8);
    commands.append(&copyable_code(
        "command",
        &format!("curl -fsSL {base}/commit | bash -s -- 'It was DNS.'"),
        sender.clone(),
    ));
    commands.append(&copyable_code(
        "reply command",
        &format!("curl -fsSL {base}/commit | bash -s -- --reply 0be0130 'Agreed!'"),
        sender.clone(),
    ));
    commands.append(&copyable_code(
        "image command",
        &format!("curl -fsSL {base}/commit | bash -s -- --image shipped.png 'Shipped!'"),
        sender.clone(),
    ));
    panel.append(&settings_section(
        "Commit from your terminal",
        "No login, no token: the script signs your commit with an SSH key that is on your GitHub account, and /dev/null checks it against the keys GitHub publishes for you.",
        &commands,
    ));

    let steps = gtk::Box::new(gtk::Orientation::Vertical, 16);
    steps.append(&terminal_step(
        1,
        "Generate a key for CI only.",
        Some((
            "key command",
            "ssh-keygen -t ed25519 -N '' -C devnull-ci -f devnull-ci",
        )),
        sender.clone(),
    ));
    let step2 = gtk::Label::new(None);
    step2.set_markup(
        "2. Add <span font_family='monospace' size='small'>devnull-ci.pub</span> to GitHub as a <a href=\"https://github.com/settings/ssh/new\">signing key</a>. It can sign /dev/null commits, but never push code or log in.",
    );
    step2.set_wrap(true);
    step2.set_xalign(0.0);
    step2.set_use_markup(true);
    steps.append(&step2);
    let step3 = gtk::Label::new(None);
    step3.set_markup(
        "3. Save <span font_family='monospace' size='small'>devnull-ci</span>, the private key, as a repository secret named <span font_family='monospace' size='small'>DEVNULL_SSH_KEY</span>, then delete both files.",
    );
    step3.set_wrap(true);
    step3.set_xalign(0.0);
    steps.append(&step3);
    steps.append(&terminal_step(
        4,
        "Add the workflow, in .github/workflows/devnull.yml.",
        Some(("workflow", TERMINAL_WORKFLOW)),
        sender,
    ));
    let inputs = [
        ("body", "The commit, 3 to 4,000 characters."),
        (
            "ssh-key",
            "The private key, from a secret. Ed25519 or RSA, without a passphrase.",
        ),
        (
            "reply-to",
            "Optional. The hash or link of a commit to reply to.",
        ),
        (
            "images",
            "Optional. Paths of JPEG, PNG or WebP files to attach, one per line, up to 3.",
        ),
    ];
    steps.append(&field_list(
        &inputs
            .iter()
            .map(|(k, v)| (*k, Some((*v).to_string())))
            .collect::<Vec<_>>(),
    ));
    let note = gtk::Label::new(Some(
        "The job prints the link to your commit, and whether it is pending review. When /dev/null refuses it, the job fails with the reason.",
    ));
    note.add_css_class("dn-muted");
    note.set_wrap(true);
    note.set_xalign(0.0);
    steps.append(&note);
    panel.append(&settings_section(
        "Commit from GitHub Actions",
        "Ship release notes when you publish a release, or anything else a workflow knows. Same signature, same moderation, same 10 commits a minute.",
        &steps,
    ));
}

fn fill_devices_settings(panel: &gtk::Box, ctx: SettingsCtx<'_>) {
    let sender = ctx.sender;
    let fields = gtk::Box::new(gtk::Orientation::Vertical, 0);
    fields.append(&field_list(&[
        ("name", Some(ctx.device_name.clone())),
        ("app", Some(devnull_auth::APP_NAME.into())),
        ("fingerprint", ctx.fingerprint.clone()),
        ("remote", Some(devnull_auth::PLATFORM.into())),
    ]));
    let actions = gtk::Box::new(gtk::Orientation::Vertical, 12);
    actions.append(&fields);
    actions.append(&action_button(
        Some("dn-monitor-symbolic"),
        "Your devices on dev-null.sh",
        false,
        {
            let sender = sender.clone();
            move || {
                sender.emit(AppMsg::OpenWeb(format!(
                    "{}/settings/devices",
                    devnull_api::default_base_url()
                )));
            }
        },
    ));
    panel.append(&settings_section(
        "This computer",
        "Signed in with a key that stays on this computer. dev-null.sh lists it by this fingerprint.",
        &actions,
    ));
    let sign_out = gtk::Box::new(gtk::Orientation::Vertical, 8);
    sign_out.append(&action_button(None, "Sign out", false, {
        let sender = sender.clone();
        move || sender.emit(AppMsg::SignOut)
    }));
    let hint = gtk::Label::new(Some(
        "Deletes the key from this computer and signs you out. The computer stays listed on dev-null.sh until you remove it there, and signing in again makes a new key.",
    ));
    hint.add_css_class("dn-muted");
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    sign_out.append(&hint);
    panel.append(&settings_section(
        "Sign out",
        "This only affects this computer.",
        &sign_out,
    ));
}

fn fill_safety_settings(panel: &gtk::Box, ctx: SettingsCtx<'_>) {
    panel.append(&settings_section(
        "Muted",
        "Their commits and replies stay out of your logs, threads, search, and suggestions, and they can't notify you. They aren't told, and you can still visit their profile.",
        &people_list(
            ctx.muted,
            "You haven't muted anyone.",
            "Unmute",
            {
                let sender = ctx.sender.clone();
                move |username| sender.emit(AppMsg::Unmute(username))
            },
            ctx.sender.clone(),
        ),
    ));
    panel.append(&settings_section(
        "Blocked",
        "Neither of you can message, follow, reply to, or star the other, or see each other's commits. Unblocking doesn't bring back follows.",
        &people_list(
            ctx.blocked,
            "You haven't blocked anyone.",
            "Unblock",
            {
                let sender = ctx.sender.clone();
                move |username| sender.emit(AppMsg::Unblock(username))
            },
            ctx.sender,
        ),
    ));
}

const TERMINAL_WORKFLOW: &str = "name: /dev/null\n\non:\n  release:\n    types: [published]\n\npermissions: {}\n\njobs:\n  commit:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: nunomaduro/dev-null.sh/.github/actions/commit@production\n        with:\n          body: |\n            Released ${{ github.event.release.name }}.\n            ${{ github.event.release.html_url }}\n          ssh-key: ${{ secrets.DEVNULL_SSH_KEY }}";

fn settings_section(title: &str, description: &str, child: &impl IsA<gtk::Widget>) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 0);
    section.add_css_class("dn-section");
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("dn-section-title");
    heading.set_xalign(0.0);
    section.append(&heading);
    let blurb = gtk::Label::new(Some(description));
    blurb.add_css_class("dn-muted");
    blurb.add_css_class("dn-section-blurb");
    blurb.set_wrap(true);
    blurb.set_max_width_chars(65);
    blurb.set_xalign(0.0);
    section.append(&blurb);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.add_css_class("dn-section-body");
    body.append(child);
    section.append(&body);
    section
}

fn github_profile(me: Option<&CurrentUser>) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 20);
    let Some(user) = me.map(|current| &current.user) else {
        wrap.append(&muted_label("Sign in to see your profile."));
        return wrap;
    };
    let hero = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    hero.append(&avatar_widget(Some(user), 56, false));
    let names = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    names.append(&name);
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-handle");
    handle.set_xalign(0.0);
    names.append(&handle);
    hero.append(&names);
    wrap.append(&hero);
    let sponsors = user
        .has_sponsors_listing
        .unwrap_or(false)
        .then(|| format!("github.com/sponsors/{}", user.username));
    wrap.append(&field_list(&[
        ("name", user.name.clone()),
        ("username", Some(format!("@{}", user.username))),
        ("bio", user.bio.clone()),
        ("company", user.company.clone()),
        ("location", user.location.clone()),
        ("website", user.website.clone()),
        ("sponsors", sponsors),
    ]));
    wrap
}

fn field_list(fields: &[(&str, Option<String>)]) -> gtk::Box {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list.add_css_class("dn-fields");
    for (index, (key, value)) in fields.iter().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.add_css_class("dn-field-row");
        if index + 1 == fields.len() {
            row.add_css_class("last");
        }
        let dt = gtk::Label::new(Some(key));
        dt.add_css_class("dn-field-key");
        dt.set_xalign(0.0);
        row.append(&dt);
        let dd = gtk::Label::new(Some(value.as_deref().unwrap_or("null")));
        dd.set_xalign(0.0);
        dd.set_wrap(true);
        dd.set_hexpand(true);
        if value.is_none() {
            dd.add_css_class("dn-mono");
            dd.add_css_class("dn-muted");
        }
        row.append(&dd);
        list.append(&row);
    }
    list
}

fn translation_settings(
    automatic: bool,
    language: Option<String>,
    languages: &[TranslationLanguage],
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let mut labels = vec!["Device language (automatic)".to_owned()];
    labels.extend(languages.iter().map(|language| {
        if language.native_name.is_empty() || language.native_name == language.name {
            language.name.clone()
        } else {
            format!("{} · {}", language.name, language.native_name)
        }
    }));
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let dropdown = gtk::DropDown::from_strings(&refs);
    dropdown.set_enable_search(true);
    let selected = language
        .as_deref()
        .and_then(|code| languages.iter().position(|item| item.code == code))
        .map(|index| index + 1)
        .unwrap_or(0);
    dropdown.set_selected(selected as u32);
    let codes: Vec<Option<String>> = std::iter::once(None)
        .chain(languages.iter().map(|item| Some(item.code.clone())))
        .collect();
    let picked = Rc::new(RefCell::new(language.clone()));
    dropdown.connect_selected_notify({
        let picked = picked.clone();
        let codes = codes.clone();
        move |drop| {
            *picked.borrow_mut() = codes.get(drop.selected() as usize).cloned().flatten();
        }
    });
    body.append(&dropdown);
    let save = gtk::Button::with_label("Save translation language");
    save.add_css_class("suggested-action");
    pointer(&save);
    let save_sender = sender.clone();
    save.connect_clicked(move |_| {
        save_sender.emit(AppMsg::SetTranslationLanguage(picked.borrow().clone()));
    });
    body.append(&save);
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
    wrap.append(&settings_section(
        "Translation language",
        "Choose the language for translated commits and replies, or follow this computer's language. Search by English or native name.",
        &body,
    ));
    wrap.append(&toggle_setting(
        "Automatically show translations",
        "Show available translations in your chosen language. Turn off to read originals first and choose Translate when you need it.",
        automatic,
        move |on| sender.emit(AppMsg::SetAutomaticTranslation(on)),
    ));
    wrap
}

fn timezone_picker(me: Option<&CurrentUser>, sender: Sender<AppMsg>) -> gtk::Box {
    let current = me.and_then(CurrentUser::timezone).map(str::to_owned);
    let zones = iana_timezones();
    let mut labels = vec!["Not set, using this computer's timezone".to_owned()];
    labels.extend(zones.iter().cloned());
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let dropdown = gtk::DropDown::from_strings(&refs);
    dropdown.set_enable_search(true);
    let selected_index = current
        .as_ref()
        .and_then(|name| zones.iter().position(|zone| zone == name))
        .map(|index| index + 1)
        .unwrap_or(0);
    dropdown.set_selected(selected_index as u32);
    let picked = Rc::new(RefCell::new(current.clone()));
    dropdown.connect_selected_notify({
        let picked = picked.clone();
        let zones = zones.clone();
        move |drop| {
            let index = drop.selected() as usize;
            *picked.borrow_mut() = if index == 0 {
                None
            } else {
                zones.get(index - 1).cloned()
            };
        }
    });
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.append(&dropdown);
    let links = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    if let Some(local) = local_timezone() {
        if current.as_deref() != Some(local.as_str()) {
            let use_local = gtk::Button::with_label(&format!("Use {local} from this computer"));
            use_local.add_css_class("flat");
            use_local.add_css_class("dn-text-btn");
            pointer(&use_local);
            let drop = dropdown.clone();
            let zones = zones.clone();
            let picked = picked.clone();
            use_local.connect_clicked(move |_| {
                *picked.borrow_mut() = Some(local.clone());
                if let Some(index) = zones.iter().position(|zone| zone == &local) {
                    drop.set_selected((index + 1) as u32);
                }
            });
            links.append(&use_local);
        }
    }
    let unset = gtk::Button::with_label("Unset");
    unset.add_css_class("flat");
    unset.add_css_class("dn-text-btn");
    pointer(&unset);
    let drop = dropdown.clone();
    let picked_unset = picked.clone();
    unset.connect_clicked(move |_| {
        *picked_unset.borrow_mut() = None;
        drop.set_selected(0);
    });
    links.append(&unset);
    body.append(&links);
    let save = gtk::Button::with_label("Save timezone");
    save.add_css_class("suggested-action");
    pointer(&save);
    save.connect_clicked(move |_| {
        sender.emit(AppMsg::SetTimezone(picked.borrow().clone()));
    });
    body.append(&save);
    settings_section(
        "Timezone",
        "Hover a commit or reply time to see it in your timezone, and in the author's when they have set one. Others see yours the same way. Leave it unset to use this computer's timezone without sharing it.",
        &body,
    )
}

fn toggle_setting(
    title: &str,
    description: &str,
    on: bool,
    on_change: impl Fn(bool) + 'static,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 8);
    copy.set_hexpand(true);
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("dn-section-title");
    heading.set_xalign(0.0);
    copy.append(&heading);
    let blurb = gtk::Label::new(Some(description));
    blurb.add_css_class("dn-muted");
    blurb.set_wrap(true);
    blurb.set_xalign(0.0);
    copy.append(&blurb);
    row.append(&copy);
    let toggle = gtk::Switch::new();
    toggle.set_valign(gtk::Align::Start);
    toggle.set_active(on);
    pointer(&toggle);
    toggle.connect_state_set(move |_, enabled| {
        on_change(enabled);
        gtk::glib::Propagation::Proceed
    });
    row.append(&toggle);
    let section = gtk::Box::new(gtk::Orientation::Vertical, 0);
    section.add_css_class("dn-section");
    section.append(&row);
    section
}

fn activity_graph_embed(user: &CurrentUser, sender: Sender<AppMsg>) -> gtk::Box {
    let base = devnull_api::default_base_url();
    let profile = user
        .user
        .html_url
        .clone()
        .unwrap_or_else(|| format!("{base}/@{}", user.username()));
    let graph = format!("{base}/@{}/graph.svg", user.username());
    let lane = lane_query(&user.user);
    let snippet = Rc::new(RefCell::new(graph_snippet(&graph, &profile, 0)));
    let picture = gtk::Picture::new();
    picture.set_can_shrink(true);
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_size_request(-1, 96);
    picture.add_css_class("dn-activity-preview-img");
    images::bind_picture(&picture, Some(&graph_preview_url(&graph, 0, &lane)));
    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.add_css_class("dn-activity-preview");
    frame.append(&picture);
    let hint = gtk::Label::new(Some(graph_theme_hint(0)));
    hint.add_css_class("dn-muted");
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    let preview = gtk::Label::new(Some(&snippet.borrow().clone()));
    preview.add_css_class("dn-code");
    preview.set_wrap(true);
    preview.set_xalign(0.0);
    preview.set_selectable(true);
    let copy = action_button(Some("dn-copy-symbolic"), "Copy Markdown", false, {
        let snippet = snippet.clone();
        let sender = sender.clone();
        move || {
            if copy_text(&snippet.borrow()) {
                sender.emit(AppMsg::Toast(
                    "Copied the Markdown. Paste it into your README.".into(),
                ));
            } else {
                sender.emit(AppMsg::Toast("fatal: could not copy the Markdown".into()));
            }
        }
    });
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.append(&segmented(
        &[
            ("Light", "dn-sun-symbolic", 0),
            ("Dark", "dn-moon-symbolic", 1),
            ("Auto", "dn-monitor-symbolic", 2),
        ],
        0,
        {
            let snippet = snippet.clone();
            let preview = preview.clone();
            let picture = picture.clone();
            let hint = hint.clone();
            let graph = graph.clone();
            let profile = profile.clone();
            let lane = lane.clone();
            move |value| {
                let next = graph_snippet(&graph, &profile, value);
                preview.set_label(&next);
                *snippet.borrow_mut() = next;
                hint.set_label(graph_theme_hint(value));
                images::bind_picture(&picture, Some(&graph_preview_url(&graph, value, &lane)));
            }
        },
    ));
    body.append(&hint);
    body.append(&frame);
    body.append(&preview);
    body.append(&copy);
    settings_section(
        "Embed your activity graph",
        "Your commit graph as an SVG for your GitHub profile README, or anywhere Markdown renders. It only shows approved commits and refreshes about once an hour.",
        &body,
    )
}

fn lane_query(user: &User) -> String {
    match user.lane.as_ref() {
        Some(Lane::Palette(index)) => index.to_string(),
        Some(Lane::Custom(hex)) => hex.clone(),
        None => "0".into(),
    }
}

fn graph_preview_url(graph: &str, theme: u8, lane: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(lane.as_bytes()).collect();
    match theme {
        1 => format!("{graph}?theme=dark&lane={encoded}"),
        2 => format!("{graph}?theme=auto&lane={encoded}"),
        _ => format!("{graph}?lane={encoded}"),
    }
}

fn graph_theme_hint(theme: u8) -> &'static str {
    match theme {
        1 => "Always dark, whatever the reader prefers.",
        2 => "Follows the color scheme of whoever is reading.",
        _ => "Always light, whatever the reader prefers.",
    }
}

fn graph_snippet(graph: &str, profile: &str, theme: u8) -> String {
    let url = match theme {
        1 => format!("{graph}?theme=dark"),
        2 => format!("{graph}?theme=auto"),
        _ => graph.to_owned(),
    };
    format!("[![{}]({url})]({profile})", "/dev/null activity")
}

fn segmented(
    options: &[(&str, &str, u8)],
    selected: u8,
    on_change: impl Fn(u8) + 'static,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row.add_css_class("dn-segmented");
    let on_change = Rc::new(on_change);
    for (label, icon, value) in options {
        let button = gtk::Button::new();
        pointer(&button);
        button.add_css_class("flat");
        button.add_css_class("dn-segment");
        if *value == selected {
            button.add_css_class("active");
        }
        let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        inner.set_halign(gtk::Align::Center);
        inner.append(&named_icon(icon, 16));
        inner.append(&gtk::Label::new(Some(label)));
        button.set_child(Some(&inner));
        let on_change = on_change.clone();
        let value = *value;
        button.connect_clicked(move |_| on_change(value));
        row.append(&button);
    }
    row
}

fn copyable_code(label: &str, code: &str, sender: Sender<AppMsg>) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let cap = gtk::Label::new(Some(label));
    cap.add_css_class("dn-field-key");
    cap.set_xalign(0.0);
    wrap.append(&cap);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("dn-code");
    row.set_overflow(gtk::Overflow::Hidden);
    let text = gtk::Label::new(Some(code));
    text.add_css_class("dn-mono");
    text.set_xalign(0.0);
    text.set_wrap(true);
    text.set_hexpand(true);
    text.set_selectable(true);
    row.append(&text);
    let copy = gtk::Button::from_icon_name("dn-copy-symbolic");
    copy.add_css_class("flat");
    copy.set_tooltip_text(Some(&format!("Copy {label}")));
    pointer(&copy);
    let code = code.to_owned();
    let label = label.to_owned();
    copy.connect_clicked(move |_| {
        if copy_text(&code) {
            sender.emit(AppMsg::Toast(format!("Copied {label}")));
        } else {
            sender.emit(AppMsg::Toast(format!("fatal: could not copy {label}")));
        }
    });
    row.append(&copy);
    wrap.append(&row);
    wrap
}

fn terminal_step(
    number: u8,
    text: &str,
    code: Option<(&str, &str)>,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let label = gtk::Label::new(Some(&format!("{number}. {text}")));
    label.set_wrap(true);
    label.set_xalign(0.0);
    wrap.append(&label);
    if let Some((name, snippet)) = code {
        wrap.append(&copyable_code(name, snippet, sender));
    }
    wrap
}

fn people_list(
    people: &[User],
    empty: &str,
    undo: &str,
    on_undo: impl Fn(String) + 'static,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if people.is_empty() {
        let label = gtk::Label::new(Some(empty));
        label.add_css_class("dn-empty");
        label.add_css_class("dn-muted");
        wrap.append(&label);
        return wrap;
    }
    wrap.add_css_class("dn-fields");
    let on_undo = Rc::new(on_undo);
    for (index, user) in people.iter().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.add_css_class("dn-field-row");
        if index + 1 == people.len() {
            row.add_css_class("last");
        }
        let open = gtk::Button::new();
        pointer(&open);
        open.add_css_class("flat");
        open.set_hexpand(true);
        let inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        inner.append(&avatar_widget(Some(user), 36, true));
        let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let name = gtk::Label::new(Some(user.display_name()));
        name.add_css_class("dn-name");
        name.set_xalign(0.0);
        col.append(&name);
        let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
        handle.add_css_class("dn-handle");
        handle.set_xalign(0.0);
        col.append(&handle);
        inner.append(&col);
        open.set_child(Some(&inner));
        let username = user.username.clone();
        let open_sender = sender.clone();
        open.connect_clicked(move |_| {
            open_sender.emit(AppMsg::OpenProfile(username.clone()));
        });
        row.append(&open);
        let action = gtk::Button::with_label(undo);
        pointer(&action);
        let username = user.username.clone();
        let on_undo = on_undo.clone();
        action.connect_clicked(move |_| on_undo(username.clone()));
        row.append(&action);
        wrap.append(&row);
    }
    wrap
}

fn synced_label(me: Option<&CurrentUser>) -> String {
    match me.and_then(|user| user.github_synced_at) {
        Some(at) => format!("Last synced {}", relative_time(Some(at))),
        None => "Last synced when you signed in".into(),
    }
}

fn iana_timezones() -> Vec<String> {
    let mut zones = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/usr/share/zoneinfo/zone.tab") {
        for line in text.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some(name) = line.split_whitespace().nth(2) {
                zones.push(name.to_owned());
            }
        }
        zones.sort();
        zones.dedup();
    }
    if zones.is_empty() {
        zones = vec![
            "UTC".into(),
            "America/New_York".into(),
            "America/Los_Angeles".into(),
            "Europe/London".into(),
            "Europe/Paris".into(),
            "Asia/Tokyo".into(),
        ];
    }
    zones
}

fn local_timezone() -> Option<String> {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|path| {
            path.to_str()
                .and_then(|value| value.split("zoneinfo/").nth(1))
                .map(str::to_owned)
        })
        .or_else(|| std::env::var("TZ").ok().filter(|value| !value.is_empty()))
}

fn toplevel() -> Option<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Window>().ok())
}

fn activity_graph(activity: &Activity, lane_hex: &str, sender: Sender<AppMsg>) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 12);
    wrap.add_css_class("dn-activity");
    wrap.set_hexpand(true);
    wrap.set_overflow(gtk::Overflow::Hidden);

    let total: i64 = activity.buckets.iter().map(|b| b.count).sum();
    let week_grid = activity.is_week_grid();
    let empty = total == 0 && !week_grid;
    let head = shrink_box(12);
    let title = gtk::Label::new(Some("Commit activity"));
    title.add_css_class("dn-activity-title");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    head.append(&title);
    head.append(&activity_summary_label(total, empty, activity.window()));
    wrap.append(&head);

    let cells = Rc::new(activity.cells());
    let year = week_grid;
    let scroll_year = activity.scale == "year";
    let scale = Rc::new(activity.scale.clone());
    let area = gtk::DrawingArea::new();
    area.set_hexpand(true);
    area.set_halign(gtk::Align::Fill);
    area.set_content_height(if year { 118 } else { 64 });
    area.set_has_tooltip(true);
    let (lr, lg, lb) = rgb(lane_hex);
    let dark = adw_is_dark();
    let (lr, lg, lb) = crate::prefs::christmas_graph_hex(dark)
        .map(|(lane, _)| rgb(lane))
        .unwrap_or((lr, lg, lb));
    let (pr, pg, pb) = crate::prefs::christmas_graph_hex(dark)
        .map(|(_, peak)| rgb(peak))
        .unwrap_or((lr, lg, lb));
    let (sr, sg, sb) = surface(dark);
    let (wr, wg, wb) = if dark {
        (0.18, 0.18, 0.19)
    } else {
        (0.93, 0.94, 0.95)
    };
    let (mr, mg, mb) = if dark {
        (0.63, 0.63, 0.65)
    } else {
        (0.36, 0.38, 0.42)
    };
    let (ir, ig, ib) = if dark {
        (0.93, 0.94, 0.95)
    } else {
        (0.071, 0.078, 0.090)
    };
    let n_cells = cells.len();
    area.connect_resize(move |area, width, _height| {
        if width <= 1 {
            return;
        }
        let height = activity_layout(year, n_cells, f64::from(width))
            .height()
            .max(0);
        if area.content_height() != height {
            area.set_content_height(height);
        }
    });
    let hover = Rc::new(Cell::new(None::<usize>));
    {
        let draw_cells = cells.clone();
        let hover = hover.clone();
        area.set_draw_func(move |_area, cairo, width, _height| {
            let layout = activity_layout(year, draw_cells.len(), width as f64);
            let hovered = hover.get();
            for (index, cell) in draw_cells.iter().enumerate() {
                let (x, y, w, h) = layout.cell_at(index);
                let t = match cell.level {
                    0 => 0.0,
                    1 => 0.32,
                    2 => 0.56,
                    3 => 0.80,
                    _ => 1.0,
                };
                if cell.level == 0 {
                    cairo.set_source_rgb(wr, wg, wb);
                } else if cell.level >= 4 {
                    cairo.set_source_rgb(pr, pg, pb);
                } else {
                    cairo.set_source_rgb(
                        sr + (lr - sr) * t,
                        sg + (lg - sg) * t,
                        sb + (lb - sb) * t,
                    );
                }
                rounded_cell(cairo, x, y, w, h, 2.0);
                let _ = cairo.fill();
                if hovered == Some(index) {
                    cairo.set_source_rgb(ir, ig, ib);
                    cairo.set_line_width(1.5);
                    rounded_cell(cairo, x, y, w, h, 2.0);
                    let _ = cairo.stroke();
                }
            }
            cairo.set_source_rgb(mr, mg, mb);
            cairo.set_font_size(11.0);
            if year {
                cairo_month_labels(cairo, &layout, &draw_cells);
                cairo_weekday_labels(cairo, &layout);
            } else {
                cairo_strip_labels(cairo, &layout, &draw_cells);
            }
        });
    }
    {
        let tips = cells.clone();
        let scale = scale.clone();
        area.connect_query_tooltip(move |area, x, y, _, tooltip| {
            let layout = activity_layout(year, tips.len(), f64::from(area.width()));
            let Some(index) = layout.hit(f64::from(x), f64::from(y)) else {
                return false;
            };
            tooltip.set_text(Some(&describe_bucket(&tips[index], &scale)));
            true
        });
    }
    {
        let motion = gtk::EventControllerMotion::new();
        let cells = cells.clone();
        let scale = scale.clone();
        let hover_motion = hover.clone();
        let area_motion = area.clone();
        motion.connect_motion(move |_, x, y| {
            let layout = activity_layout(year, cells.len(), f64::from(area_motion.width()));
            let next = layout.hit(x, y);
            if hover_motion.get() == next {
                return;
            }
            hover_motion.set(next);
            area_motion.queue_draw();
            if next.is_some() {
                area_motion.set_cursor_from_name(Some("pointer"));
            } else {
                area_motion.set_cursor_from_name(Some("default"));
            }
            let period = next.map(|index| activity_period(&cells[index].date, &scale));
            if let Some(list) = enclosing_list(&area_motion) {
                set_activity_period(&list, period.as_deref());
            }
        });
        let hover_leave = hover.clone();
        let area_leave = area.clone();
        motion.connect_leave(move |_| {
            hover_leave.set(None);
            area_leave.queue_draw();
            area_leave.set_cursor_from_name(Some("default"));
            if let Some(list) = enclosing_list(&area_leave) {
                set_activity_period(&list, None);
            }
        });
        area.add_controller(motion);
    }
    {
        let click = gtk::GestureClick::new();
        let cells = cells.clone();
        let scale = scale.clone();
        let area_click = area.clone();
        click.connect_released(move |_, _, x, y| {
            let layout = activity_layout(year, cells.len(), f64::from(area_click.width()));
            let Some(index) = layout.hit(x, y) else {
                return;
            };
            let period = activity_period(&cells[index].date, &scale);
            let Some(list) = enclosing_list(&area_click) else {
                sender.emit(AppMsg::ProfileTab(ProfileFeed::Commits));
                return;
            };
            set_activity_period(&list, Some(&period));
            if !scroll_to_period(&list, &period) {
                sender.emit(AppMsg::ProfileTab(ProfileFeed::Commits));
            }
        });
        area.add_controller(click);
    }

    if scroll_year {
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        scroll.set_hexpand(true);
        scroll.set_propagate_natural_width(false);
        scroll.set_min_content_width(0);
        scroll.set_child(Some(&area));
        wrap.append(&scroll);
    } else {
        wrap.append(&area);
    }
    wrap.append(&activity_legend(lane_hex, dark));
    wrap
}

fn activity_summary_copy(total: i64, window: &str) -> (String, String) {
    (
        total.to_string(),
        format!("{} {window}", if total == 1 { "commit" } else { "commits" }),
    )
}

fn activity_summary_label(total: i64, empty: bool, window: &str) -> gtk::Box {
    let summary = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    summary.set_halign(gtk::Align::End);
    if empty {
        let none = gtk::Label::new(Some("No commits yet"));
        none.add_css_class("dn-muted");
        summary.append(&none);
        return summary;
    }
    let (count, rest) = activity_summary_copy(total, window);
    let number = gtk::Label::new(Some(&count));
    number.add_css_class("dn-activity-count");
    number.add_css_class("dn-mono");
    summary.append(&number);
    let caption = gtk::Label::new(Some(&rest));
    caption.add_css_class("dn-muted");
    shrink_label(&caption);
    summary.append(&caption);
    summary
}

struct ActivityLayout {
    cols: usize,
    rows: usize,
    n: usize,
    cell_w: f64,
    cell_h: f64,
    gap: f64,
    origin_x: f64,
    origin_y: f64,
}

fn activity_layout(year: bool, n: usize, width: f64) -> ActivityLayout {
    let gap = 3.0;
    if year {
        let cols = n.div_ceil(7).max(1);
        let origin_x = 28.0;
        let origin_y = 16.0;
        let avail = (width - origin_x - gap * cols.saturating_sub(1) as f64).max(56.0);
        let cell = (avail / cols as f64).clamp(8.0, 13.0);
        ActivityLayout {
            cols,
            rows: 7,
            n,
            cell_w: cell,
            cell_h: cell,
            gap,
            origin_x,
            origin_y,
        }
    } else {
        let cols = n.max(1);
        let avail = (width - gap * cols.saturating_sub(1) as f64).max(24.0);
        ActivityLayout {
            cols,
            rows: 1,
            n,
            cell_w: avail / cols as f64,
            cell_h: 44.0,
            gap,
            origin_x: 0.0,
            origin_y: 0.0,
        }
    }
}

impl ActivityLayout {
    fn height(&self) -> i32 {
        let labels = if self.rows == 1 { 18.0 } else { 0.0 };
        (self.origin_y
            + self.rows as f64 * self.cell_h
            + self.rows.saturating_sub(1) as f64 * self.gap
            + labels)
            .ceil() as i32
    }

    fn cell_at(&self, index: usize) -> (f64, f64, f64, f64) {
        let (col, row) = if self.rows == 7 {
            (index / 7, index % 7)
        } else {
            (index, 0)
        };
        (
            self.origin_x + col as f64 * (self.cell_w + self.gap),
            self.origin_y + row as f64 * (self.cell_h + self.gap),
            self.cell_w,
            self.cell_h,
        )
    }

    fn hit(&self, x: f64, y: f64) -> Option<usize> {
        (0..self.n).find(|&index| {
            let (cx, cy, w, h) = self.cell_at(index);
            x >= cx && x < cx + w && y >= cy && y < cy + h
        })
    }
}

fn cairo_month_labels(
    cairo: &gtk::cairo::Context,
    layout: &ActivityLayout,
    cells: &[ActivityCell],
) {
    let mut last_month = None;
    for col in 0..layout.cols {
        let Some(cell) = cells.get(col * 7) else {
            continue;
        };
        let Some(day) = bucket_day(&cell.date) else {
            continue;
        };
        let month = day.month();
        let next_is_close = col == 0
            && (1..3).any(|ahead| {
                cells
                    .get((col + ahead) * 7)
                    .and_then(|next| bucket_day(&next.date))
                    .is_some_and(|next| next.month() != month)
            });
        if last_month == Some(month) || next_is_close {
            continue;
        }
        last_month = Some(month);
        let (x, _, _, _) = layout.cell_at(col * 7);
        cairo.move_to(x, 12.0);
        let _ = cairo.show_text(&day.format("%b").to_string());
    }
}

fn cairo_weekday_labels(cairo: &gtk::cairo::Context, layout: &ActivityLayout) {
    for (row, label) in ["", "Mon", "", "Wed", "", "Fri", ""]
        .into_iter()
        .enumerate()
    {
        if label.is_empty() {
            continue;
        }
        let (_, y, _, h) = layout.cell_at(row);
        cairo.move_to(0.0, y + h * 0.78);
        let _ = cairo.show_text(label);
    }
}

fn cairo_strip_labels(
    cairo: &gtk::cairo::Context,
    layout: &ActivityLayout,
    cells: &[ActivityCell],
) {
    let n = cells.len();
    for (index, cell) in cells.iter().enumerate() {
        let Some(label) = strip_label(cell, index, n) else {
            continue;
        };
        let (x, y, _, h) = layout.cell_at(index);
        cairo.move_to(x, y + h + 13.0);
        let _ = cairo.show_text(&label);
    }
}

fn strip_label(cell: &ActivityCell, index: usize, n: usize) -> Option<String> {
    let day = bucket_day(&cell.date)?;
    if cell.date.contains('T') {
        let local = day.with_timezone(&Local);
        return (local.hour() % 6 == 0 && index + 2 < n).then(|| local.format("%H:%M").to_string());
    }
    if n <= 7 {
        return Some(format!("{} {}", day.format("%a"), day.format("%-d")));
    }
    (day.weekday().num_days_from_sunday() == 1 && index + 3 < n)
        .then(|| format!("{} {}", day.format("%b"), day.format("%-d")))
}

fn bucket_day(date: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(date) {
        return Some(parsed.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|naive| naive.and_utc())
}

fn describe_bucket(cell: &ActivityCell, scale: &str) -> String {
    let commits = if cell.count == 0 {
        "No commits".to_owned()
    } else if cell.count == 1 {
        "1 commit".to_owned()
    } else {
        format!("{} commits", cell.count)
    };
    let Some(day) = bucket_day(&cell.date) else {
        return commits;
    };
    if scale != "day" {
        let formatted = if matches!(scale, "year" | "half") {
            day.format("%b %-d, %Y").to_string()
        } else {
            day.format("%a, %b %-d").to_string()
        };
        return format!("{commits} on {formatted}");
    }
    let start = day.with_timezone(&Local);
    let end = start + ChronoDuration::hours(1);
    let today = Local::now().date_naive();
    let when = if start.date_naive() == today {
        "today"
    } else {
        "yesterday"
    };
    format!(
        "{commits} between {} and {} {when}",
        start.format("%H:%M"),
        end.format("%H:%M")
    )
}

fn activity_legend(lane_hex: &str, dark: bool) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row.set_halign(gtk::Align::End);
    let less = gtk::Label::new(Some("Less"));
    less.add_css_class("dn-muted");
    less.add_css_class("dn-activity-legend-label");
    row.append(&less);
    let (lr, lg, lb) = rgb(lane_hex);
    let (lr, lg, lb) = crate::prefs::christmas_graph_hex(dark)
        .map(|(lane, _)| rgb(lane))
        .unwrap_or((lr, lg, lb));
    let (pr, pg, pb) = crate::prefs::christmas_graph_hex(dark)
        .map(|(_, peak)| rgb(peak))
        .unwrap_or((lr, lg, lb));
    let (sr, sg, sb) = surface(dark);
    let (wr, wg, wb) = if dark {
        (0.18, 0.18, 0.19)
    } else {
        (0.93, 0.94, 0.95)
    };
    for level in 0..=4 {
        let swatch = gtk::DrawingArea::new();
        swatch.set_content_width(10);
        swatch.set_content_height(10);
        let t = match level {
            0 => 0.0,
            1 => 0.32,
            2 => 0.56,
            3 => 0.80,
            _ => 1.0,
        };
        swatch.set_draw_func(move |_, cairo, width, height| {
            if level == 0 {
                cairo.set_source_rgb(wr, wg, wb);
            } else if level >= 4 {
                cairo.set_source_rgb(pr, pg, pb);
            } else {
                cairo.set_source_rgb(sr + (lr - sr) * t, sg + (lg - sg) * t, sb + (lb - sb) * t);
            }
            rounded_cell(cairo, 0.0, 0.0, f64::from(width), f64::from(height), 2.0);
            let _ = cairo.fill();
        });
        row.append(&swatch);
    }
    let more = gtk::Label::new(Some("More"));
    more.add_css_class("dn-muted");
    more.add_css_class("dn-activity-legend-label");
    row.append(&more);
    row
}

fn rounded_cell(cairo: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    cairo.new_sub_path();
    cairo.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cairo.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cairo.arc(
        x + r,
        y + h - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cairo.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cairo.close_path();
}

fn streaks_row(streaks: &Streaks, lane_hex: &str) -> gtk::Box {
    let row = shrink_box(8);
    row.add_css_class("dn-streaks");
    row.append(&streak_phrase(
        "longest streak",
        streaks.longest,
        if streaks.longest == 1 { "day" } else { "days" },
    ));
    if streaks.current > 0 {
        let current = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let dot = gtk::DrawingArea::new();
        dot.set_content_width(8);
        dot.set_content_height(8);
        dot.set_valign(gtk::Align::Center);
        let (lr, lg, lb) = rgb(lane_hex);
        dot.set_draw_func(move |_, cairo, width, height| {
            cairo.set_source_rgb(lr, lg, lb);
            cairo.arc(
                f64::from(width) / 2.0,
                f64::from(height) / 2.0,
                4.0,
                0.0,
                std::f64::consts::TAU,
            );
            let _ = cairo.fill();
        });
        current.append(&dot);
        current.append(&streak_phrase("current", streaks.current, ""));
        row.append(&current);
    }
    row
}

fn streak_phrase(prefix: &str, value: i64, suffix: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let lead = gtk::Label::new(Some(prefix));
    lead.add_css_class("dn-mono");
    lead.add_css_class("dn-muted");
    row.append(&lead);
    let number = gtk::Label::new(Some(&value.to_string()));
    number.add_css_class("dn-mono");
    number.add_css_class("dn-name");
    row.append(&number);
    if !suffix.is_empty() {
        let rest = gtk::Label::new(Some(suffix));
        rest.add_css_class("dn-mono");
        rest.add_css_class("dn-muted");
        row.append(&rest);
    }
    row
}

fn achievements_shelf(
    achievements: &Achievements,
    lane_hex: &str,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Vertical, 10);
    wrap.add_css_class("dn-achievements");
    wrap.set_hexpand(true);

    let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let open = gtk::Button::new();
    pointer(&open);
    open.add_css_class("flat");
    open.add_css_class("dn-achievements-open");
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    inner.append(&named_icon("dn-award-symbolic", 16));
    let title = gtk::Label::new(Some(&achievements.label()));
    title.add_css_class("dn-name");
    title.add_css_class("dn-mono");
    ellipsize_label(&title);
    inner.append(&title);
    open.set_child(Some(&inner));
    let inspect = sender.clone();
    open.connect_clicked(move |_| inspect.emit(AppMsg::InspectAchievements));
    head.append(&open);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    head.append(&spacer);
    let more = gtk::Button::new();
    pointer(&more);
    more.add_css_class("flat");
    more.add_css_class("dn-achievements-more");
    let more_inner = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let unlocked = gtk::Label::new(Some(&format!(
        "{} / {} unlocked",
        achievements.unlocked_count(),
        achievements.badges.len()
    )));
    unlocked.add_css_class("dn-mono");
    unlocked.add_css_class("dn-muted");
    more_inner.append(&unlocked);
    more_inner.append(&named_icon("dn-chevron-right-symbolic", 14));
    more.set_child(Some(&more_inner));
    let more_sender = sender.clone();
    more.connect_clicked(move |_| more_sender.emit(AppMsg::InspectAchievements));
    head.append(&more);
    wrap.append(&head);

    wrap.append(&xp_progress(achievements, lane_hex));
    wrap.append(&achievements_badge_row(achievements, lane_hex, sender));
    wrap
}

fn achievements_badge_row(
    achievements: &Achievements,
    lane_hex: &str,
    sender: Sender<AppMsg>,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 0);
    row.add_css_class("dn-badge-row");
    row.set_hexpand(true);

    let flow = gtk::FlowBox::new();
    flow.set_selection_mode(gtk::SelectionMode::None);
    flow.set_activate_on_single_click(false);
    flow.set_min_children_per_line(1);
    flow.set_max_children_per_line(16);
    flow.set_column_spacing(8);
    flow.set_row_spacing(8);
    flow.set_homogeneous(false);
    flow.set_hexpand(true);
    flow.set_halign(gtk::Align::Fill);
    flow.set_valign(gtk::Align::Start);
    flow.add_css_class("dn-badge-flow");

    let (popover, title, detail) = badge_hover_popover();
    popover.set_parent(&row);
    row.connect_destroy({
        let popover = popover.clone();
        move |_| {
            popover.popdown();
            if popover.parent().is_some() {
                popover.unparent();
            }
        }
    });

    let hover = HoverPopover::new(popover.clone(), row.clone(), title, detail);
    hover.bind_surface(&popover);
    for badge in &achievements.badges {
        let chip = badge_chip(badge, lane_hex, sender.clone());
        hover.bind_trigger(&chip, badge_hover_copy(badge));
        chip.connect_clicked({
            let hover = hover.clone();
            move |_| hover.dismiss()
        });
        flow.insert(&chip, -1);
    }
    row.append(&flow);
    row
}

fn badge_hover_popover() -> (gtk::Popover, gtk::Label, gtk::Label) {
    let popover = gtk::Popover::new();
    popover.set_autohide(false);
    popover.set_has_arrow(true);
    popover.set_position(gtk::PositionType::Top);
    popover.set_can_focus(false);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
    body.add_css_class("dn-badge-tooltip");
    let title = gtk::Label::new(None);
    title.add_css_class("dn-badge-tooltip-title");
    title.set_xalign(0.0);
    title.set_wrap(true);
    title.set_max_width_chars(32);
    body.append(&title);
    let detail = gtk::Label::new(None);
    detail.add_css_class("dn-badge-tooltip-detail");
    detail.set_xalign(0.0);
    detail.set_wrap(true);
    detail.set_max_width_chars(32);
    body.append(&detail);
    popover.set_child(Some(&body));
    (popover, title, detail)
}

fn badge_hover_copy(badge: &Badge) -> (String, String) {
    let status = if badge.unlocked {
        "✓".into()
    } else {
        format!("({}/{})", badge.progress, badge.target)
    };
    (
        format!("{} {status}", badge.name),
        badge.description.clone(),
    )
}

struct HoverPopover {
    popover: gtk::Popover,
    parent: gtk::Widget,
    title: gtk::Label,
    detail: gtk::Label,
    show: Rc<RefCell<Option<glib::SourceId>>>,
    hide: Rc<RefCell<Option<glib::SourceId>>>,
}

impl HoverPopover {
    fn new(
        popover: gtk::Popover,
        parent: impl IsA<gtk::Widget>,
        title: gtk::Label,
        detail: gtk::Label,
    ) -> Rc<Self> {
        Rc::new(Self {
            popover,
            parent: parent.upcast(),
            title,
            detail,
            show: Rc::new(RefCell::new(None)),
            hide: Rc::new(RefCell::new(None)),
        })
    }

    fn cancel(slot: &RefCell<Option<glib::SourceId>>) {
        if let Some(id) = slot.borrow_mut().take() {
            try_remove_source(id);
        }
    }

    fn bind_trigger(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>, copy: (String, String)) {
        let widget = widget.upcast_ref::<gtk::Widget>().clone();
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter({
            let this = self.clone();
            let widget = widget.clone();
            let (title, detail) = copy;
            move |controller, _, _| {
                if is_mouse_hover(controller) {
                    this.title.set_label(&title);
                    this.detail.set_label(&detail);
                    this.detail.set_visible(!detail.is_empty());
                    this.schedule_show(&widget);
                }
            }
        });
        motion.connect_leave({
            let this = self.clone();
            move |_| this.schedule_hide()
        });
        widget.add_controller(motion);
    }

    fn bind_surface(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>) {
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter({
            let this = self.clone();
            move |controller, _, _| {
                if is_mouse_hover(controller) {
                    Self::cancel(&this.hide);
                }
            }
        });
        motion.connect_leave({
            let this = self.clone();
            move |_| this.schedule_hide()
        });
        widget.add_controller(motion);
    }

    fn schedule_show(&self, over: &gtk::Widget) {
        Self::cancel(&self.hide);
        if self.popover.is_visible() {
            self.point_at(over);
            return;
        }
        Self::cancel(&self.show);
        let popover = self.popover.clone();
        let parent = self.parent.clone();
        let over = over.clone();
        let show = self.show.clone();
        *self.show.borrow_mut() = Some(glib::timeout_add_local_once(
            Duration::from_millis(150),
            move || {
                show.borrow_mut().take();
                if let Some(rect) = widget_rect(&over, &parent) {
                    popover.set_pointing_to(Some(&rect));
                }
                popover.popup();
            },
        ));
    }

    fn schedule_hide(&self) {
        Self::cancel(&self.show);
        if !self.popover.is_visible() {
            return;
        }
        Self::cancel(&self.hide);
        let popover = self.popover.clone();
        let hide = self.hide.clone();
        *self.hide.borrow_mut() = Some(glib::timeout_add_local_once(
            Duration::from_millis(100),
            move || {
                hide.borrow_mut().take();
                popover.popdown();
            },
        ));
    }

    fn point_at(&self, over: &gtk::Widget) {
        if let Some(rect) = widget_rect(over, &self.parent) {
            self.popover.set_pointing_to(Some(&rect));
        }
    }

    fn dismiss(&self) {
        Self::cancel(&self.show);
        Self::cancel(&self.hide);
        self.popover.popdown();
    }
}

fn widget_rect(child: &gtk::Widget, parent: &gtk::Widget) -> Option<gtk::gdk::Rectangle> {
    let bounds = child.compute_bounds(parent)?;
    Some(gtk::gdk::Rectangle::new(
        bounds.x() as i32,
        bounds.y() as i32,
        bounds.width().max(1.0) as i32,
        bounds.height().max(1.0) as i32,
    ))
}

#[cfg(test)]
const BADGE_ROW_GAP: i32 = 8;

#[cfg(test)]
fn visible_badge_count(widths: &[i32], more_width: i32, available: i32) -> usize {
    if widths.is_empty() || available <= 1 {
        return 0;
    }
    let total =
        widths.iter().sum::<i32>() + BADGE_ROW_GAP * (widths.len().saturating_sub(1) as i32);
    let mut used = 0;
    let mut count = 0;
    for width in widths {
        let next = if count == 0 {
            *width
        } else {
            used + BADGE_ROW_GAP + *width
        };
        if total > available && next + BADGE_ROW_GAP + more_width > available {
            break;
        }
        used = next;
        count += 1;
    }
    count
}

#[cfg(test)]
fn badge_more_label(hidden: usize) -> String {
    format!("+{hidden} more")
}

fn xp_progress(achievements: &Achievements, lane_hex: &str) -> gtk::Box {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let left = gtk::Label::new(Some(&achievements.xp_label()));
    left.add_css_class("dn-mono");
    left.add_css_class("dn-muted");
    left.add_css_class("dn-xp-meta");
    left.set_hexpand(true);
    left.set_xalign(0.0);
    meta.append(&left);
    let right = gtk::Label::new(Some(&achievements.next_rank_label()));
    right.add_css_class("dn-mono");
    right.add_css_class("dn-muted");
    right.add_css_class("dn-xp-meta");
    right.set_xalign(1.0);
    meta.append(&right);
    col.append(&meta);
    col.append(&xp_bar(achievements.level_progress, lane_hex));
    col
}

fn xp_bar(progress: i64, lane_hex: &str) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.add_css_class("dn-xp-bar");
    area.set_content_height(6);
    area.set_hexpand(true);
    let t = (progress as f64 / 100.0).clamp(0.0, 1.0);
    let (lr, lg, lb) = rgb(lane_hex);
    let dark = adw_is_dark();
    let (wr, wg, wb) = if dark {
        (0.18, 0.18, 0.19)
    } else {
        (0.93, 0.94, 0.95)
    };
    area.set_draw_func(move |_, cairo, width, height| {
        let w = f64::from(width);
        let h = f64::from(height);
        cairo.set_source_rgb(wr, wg, wb);
        rounded_cell(cairo, 0.0, 0.0, w, h, h / 2.0);
        let _ = cairo.fill();
        let fill = w * t;
        if fill > 0.0 {
            cairo.set_source_rgb(lr, lg, lb);
            rounded_cell(cairo, 0.0, 0.0, fill.max(h), h, h / 2.0);
            let _ = cairo.fill();
        }
    });
    area
}

fn badge_face(badge: &Badge, lane_hex: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("dn-badge");
    if badge.unlocked {
        row.add_css_class("unlocked");
        row.add_css_class(&hex_tone_class(lane_hex));
        let motion = gtk::EventControllerMotion::new();
        let hover = row.clone();
        motion.connect_enter(move |_, _, _| hover.add_css_class("hover"));
        let hover = row.clone();
        motion.connect_leave(move |_| hover.remove_css_class("hover"));
        row.add_controller(motion);
    } else {
        row.add_css_class("locked");
    }
    row.append(&badge_icon(&badge.icon, 14));
    let name = gtk::Label::new(Some(&badge.name));
    name.add_css_class("dn-mono");
    row.append(&name);
    if !badge.unlocked && badge.target > 1 {
        let progress = gtk::Label::new(Some(&format!("({}/{})", badge.progress, badge.target)));
        progress.add_css_class("dn-mono");
        progress.add_css_class("dn-muted");
        row.append(&progress);
    }
    row
}

fn badge_chip(badge: &Badge, lane_hex: &str, sender: Sender<AppMsg>) -> gtk::Button {
    let btn = gtk::Button::new();
    pointer(&btn);
    btn.add_css_class("flat");
    btn.add_css_class("dn-badge-chip");
    btn.set_halign(gtk::Align::Start);
    btn.set_hexpand(false);
    btn.set_child(Some(&badge_face(badge, lane_hex)));
    btn.connect_clicked(move |_| {
        sender.emit(AppMsg::InspectAchievements);
    });
    btn
}

fn badge_icon(icon: &str, pixel_size: i32) -> gtk::Widget {
    match icon {
        "pastel-de-nata" | "pastel" | "sweet_tooth" | "sweet-tooth" => {
            pastel_icon(pixel_size).upcast()
        }
        "mushroom-cloud" | "whoopsie" => status_icon("mushroom-cloud.svg", pixel_size).upcast(),
        _ => named_icon(badge_icon_name(icon), pixel_size).upcast(),
    }
}

fn status_icon(file: &str, pixel_size: i32) -> gtk::Image {
    let image = gtk::Image::from_file(
        resources_dir()
            .join("icons/hicolor/scalable/status")
            .join(file),
    );
    image.set_pixel_size(pixel_size);
    image
}

fn badge_icon_name(icon: &str) -> &'static str {
    match icon {
        "terminal" => "dn-terminal-symbolic",
        "file-code" => "dn-file-code-symbolic",
        "flame" => "dn-flame-symbolic",
        "zap" => "dn-zap-symbolic",
        "server" => "dn-server-symbolic",
        "box" => "dn-box-symbolic",
        "shield" => "dn-shield-symbolic",
        "star" => "dn-star-symbolic",
        "sparkles" => "dn-sparkles-symbolic",
        "git-merge" => "dn-git-merge-symbolic",
        "git-commit-horizontal" | "git-blame" => "dn-git-commit-horizontal-symbolic",
        "key" => "dn-key-symbolic",
        _ => "dn-terminal-symbolic",
    }
}

fn moderation_history_trigger(history: &ModerationHistory, sender: Sender<AppMsg>) -> gtk::Button {
    let timeout_label = if history.timeouts_count == 1 {
        "1 timeout".into()
    } else {
        format!("{} timeouts", history.timeouts_count)
    };
    let ban_label = if history.bans_count == 1 {
        "1 ban".into()
    } else {
        format!("{} bans", history.bans_count)
    };
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("dn-moderation-history");
    btn.set_halign(gtk::Align::Start);
    btn.set_tooltip_text(Some("View moderation history"));
    pointer(&btn);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.append(&named_icon("dn-shield-symbolic", 18));
    let label = gtk::Label::new(Some(&format!("{timeout_label} · {ban_label}")));
    label.add_css_class("dn-mono");
    label.add_css_class("dn-muted");
    label.set_xalign(0.0);
    row.append(&label);
    btn.set_child(Some(&row));
    btn.connect_clicked(move |_| sender.emit(AppMsg::InspectModerationHistory));
    btn
}

pub fn moderation_history_dialog(history: &ModerationHistory) -> adw::Dialog {
    let dialog = adw::Dialog::new();
    dialog.set_title("Moderation history");
    dialog.set_content_width(480);
    dialog.set_content_height(520);
    dialog.set_follows_content_size(false);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.add_css_class("dn-moderation-history-dialog");
    body.set_margin_top(8);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);

    let title = gtk::Label::new(Some("Moderation history"));
    title.add_css_class("dn-title");
    title.set_xalign(0.0);
    body.append(&title);

    let blurb = gtk::Label::new(Some(
        "This record of timeouts and bans is visible to you and site moderators.",
    ));
    blurb.add_css_class("dn-muted");
    blurb.set_wrap(true);
    blurb.set_xalign(0.0);
    body.append(&blurb);

    body.append(&moderation_history_section(
        "Timeouts",
        "dn-clock-3-symbolic",
        history.timeouts_count,
        history.timeouts.is_empty(),
        "No timeouts recorded.",
        |list| {
            for timeout in &history.timeouts {
                list.append(&moderation_timeout_row(timeout));
            }
        },
    ));
    body.append(&moderation_history_section(
        "Bans",
        "dn-ban-symbolic",
        history.bans_count,
        history.bans.is_empty(),
        "No bans recorded.",
        |list| {
            for ban in &history.bans {
                list.append(&moderation_ban_row(ban));
            }
        },
    ));

    scroll.set_child(Some(&body));
    toolbar.set_content(Some(&scroll));
    dialog.set_child(Some(&toolbar));
    dialog
}

fn moderation_history_section(
    heading: &str,
    icon: &str,
    count: i64,
    empty: bool,
    empty_label: &str,
    fill: impl FnOnce(&gtk::Box),
) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    section.add_css_class("dn-moderation-section");
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    head.append(&named_icon(icon, 16));
    let title = gtk::Label::new(Some(heading));
    title.add_css_class("dn-title");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    head.append(&title);
    let n = gtk::Label::new(Some(&count.to_string()));
    n.add_css_class("dn-mono");
    n.add_css_class("dn-muted");
    head.append(&n);
    section.append(&head);
    if empty {
        let empty = gtk::Label::new(Some(empty_label));
        empty.add_css_class("dn-muted");
        empty.set_xalign(0.0);
        section.append(&empty);
    } else {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        fill(&list);
        section.append(&list);
    }
    section
}

fn moderation_timeout_row(timeout: &devnull_api::ModerationTimeout) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
    row.add_css_class("dn-moderation-row");
    row.set_margin_top(8);
    row.set_margin_bottom(8);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let reason = gtk::Label::new(Some(&timeout.reason));
    reason.set_xalign(0.0);
    reason.set_hexpand(true);
    reason.set_wrap(true);
    top.append(&reason);
    if !timeout.duration.is_empty() {
        let duration = gtk::Label::new(Some(&timeout.duration));
        duration.add_css_class("dn-mono");
        duration.add_css_class("dn-muted");
        top.append(&duration);
    }
    row.append(&top);
    let range = match (timeout.started_at, timeout.ends_at) {
        (Some(start), Some(end)) => Some(format!(
            "{} → {}",
            start.with_timezone(&Local).format("%a, %d %b %Y %H:%M"),
            end.with_timezone(&Local).format("%a, %d %b %Y %H:%M")
        )),
        (Some(start), None) => Some(
            start
                .with_timezone(&Local)
                .format("%a, %d %b %Y %H:%M")
                .to_string(),
        ),
        _ => None,
    };
    if let Some(range) = range {
        let when = gtk::Label::new(Some(&range));
        when.add_css_class("dn-muted");
        when.set_xalign(0.0);
        when.set_wrap(true);
        row.append(&when);
    }
    row
}

fn moderation_ban_row(ban: &devnull_api::ModerationBan) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
    row.add_css_class("dn-moderation-row");
    row.set_margin_top(8);
    row.set_margin_bottom(8);
    let reason = gtk::Label::new(Some(&ban.reason));
    reason.set_xalign(0.0);
    reason.set_wrap(true);
    row.append(&reason);
    if let Some(at) = ban.banned_at {
        let when = gtk::Label::new(Some(
            &at.with_timezone(&Local)
                .format("%a, %d %b %Y %H:%M")
                .to_string(),
        ));
        when.add_css_class("dn-muted");
        when.set_xalign(0.0);
        row.append(&when);
    }
    row
}

pub fn achievements_dialog(
    achievements: &Achievements,
    user: &User,
    lane_hex: &str,
    lane_class_name: &str,
) -> adw::Dialog {
    let dialog = adw::Dialog::new();
    dialog.set_title("Developer Achievements");
    dialog.set_content_width(560);
    dialog.set_content_height(640);
    dialog.set_follows_content_size(false);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.add_css_class("dn-achievements-dialog");
    body.set_margin_top(8);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);

    let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let title = gtk::Label::new(Some("Developer Achievements"));
    title.add_css_class("dn-title");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    head.append(&title);
    let chip = gtk::Label::new(Some(&achievements.label()));
    chip.add_css_class("dn-achievements-chip");
    chip.add_css_class(&hex_tone_class(lane_hex));
    head.append(&chip);
    body.append(&head);

    let sub = gtk::Label::new(Some(&format!(
        "@{} · {} XP · {}/{} badges unlocked",
        user.username,
        achievements.xp,
        achievements.unlocked_count(),
        achievements.badges.len()
    )));
    sub.add_css_class("dn-mono");
    sub.add_css_class("dn-muted");
    sub.set_xalign(0.0);
    body.append(&sub);

    let progress = gtk::Box::new(gtk::Orientation::Vertical, 0);
    progress.add_css_class("dn-xp-card");
    progress.set_margin_top(4);
    progress.append(&xp_progress(achievements, lane_hex));
    body.append(&progress);

    let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tabs.add_css_class("dn-achieve-tabs");
    let badges_tab = gtk::Button::with_label(&format!("Badges ({})", achievements.badges.len()));
    let ranks_tab = gtk::Button::with_label(&format!("Unix Ranks ({})", achievements.ranks.len()));
    pointer(&badges_tab);
    pointer(&ranks_tab);
    badges_tab.add_css_class("flat");
    ranks_tab.add_css_class("flat");
    badges_tab.add_css_class("dn-achieve-tab");
    ranks_tab.add_css_class("dn-achieve-tab");
    badges_tab.add_css_class("active");
    badges_tab.add_css_class(lane_class_name);
    ranks_tab.add_css_class(lane_class_name);
    tabs.append(&badges_tab);
    tabs.append(&ranks_tab);
    body.append(&tabs);

    let stack = gtk::Stack::new();
    stack.set_vhomogeneous(false);
    stack.add_named(&achievement_badges_page(achievements), Some("badges"));
    stack.add_named(
        &achievement_ranks_page(achievements, lane_class_name),
        Some("ranks"),
    );
    let stack_badges = stack.clone();
    let stack_ranks = stack.clone();
    let badges_btn = badges_tab.clone();
    let ranks_btn = ranks_tab.clone();
    badges_tab.connect_clicked(move |_| {
        stack_badges.set_visible_child_name("badges");
        badges_btn.add_css_class("active");
        ranks_btn.remove_css_class("active");
    });
    let badges_btn = badges_tab.clone();
    let ranks_btn = ranks_tab.clone();
    ranks_tab.connect_clicked(move |_| {
        stack_ranks.set_visible_child_name("ranks");
        ranks_btn.add_css_class("active");
        badges_btn.remove_css_class("active");
    });
    body.append(&stack);

    let foot = gtk::Label::new(Some(
        "XP: 10/commit · 15/day streak · 5/star received · 5/reply · 2/star given",
    ));
    foot.add_css_class("dn-mono");
    foot.add_css_class("dn-muted");
    foot.add_css_class("dn-xp-footnote");
    foot.set_wrap(true);
    foot.set_xalign(0.5);
    body.append(&foot);

    scroll.set_child(Some(&body));
    toolbar.set_content(Some(&scroll));
    dialog.set_child(Some(&toolbar));
    dialog
}

fn achievement_badges_page(achievements: &Achievements) -> gtk::FlowBox {
    let grid = gtk::FlowBox::new();
    grid.set_selection_mode(gtk::SelectionMode::None);
    grid.set_min_children_per_line(1);
    grid.set_max_children_per_line(2);
    grid.set_column_spacing(8);
    grid.set_row_spacing(8);
    grid.set_homogeneous(true);
    for badge in &achievements.badges {
        grid.insert(&achievement_badge_card(badge), -1);
    }
    grid
}

fn achievement_badge_card(badge: &Badge) -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("dn-badge-card");
    if !badge.unlocked {
        card.add_css_class("locked");
    }
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let icon_wrap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    icon_wrap.add_css_class("dn-badge-icon");
    icon_wrap.set_halign(gtk::Align::Center);
    icon_wrap.set_valign(gtk::Align::Center);
    icon_wrap.append(&badge_icon(&badge.icon, 14));
    top.append(&icon_wrap);
    let name = gtk::Label::new(Some(&badge.name));
    name.add_css_class("dn-name");
    name.add_css_class("dn-mono");
    name.set_xalign(0.0);
    name.set_hexpand(true);
    top.append(&name);
    let status = gtk::Label::new(Some(&if badge.unlocked {
        "✓".to_owned()
    } else {
        format!("{}/{}", badge.progress, badge.target)
    }));
    status.add_css_class("dn-mono");
    status.add_css_class(if badge.unlocked {
        "dn-badge-done"
    } else {
        "dn-muted"
    });
    top.append(&status);
    card.append(&top);
    if !badge.description.is_empty() {
        let desc = gtk::Label::new(Some(&badge.description));
        desc.add_css_class("dn-muted");
        desc.set_wrap(true);
        desc.set_xalign(0.0);
        card.append(&desc);
    }
    if !badge.unlocked && badge.target > 1 {
        let frac = (badge.progress as f64 / badge.target as f64).clamp(0.0, 1.0);
        card.append(&xp_bar((frac * 100.0).round() as i64, "#8a8d91"));
    }
    card
}

fn achievement_ranks_page(achievements: &Achievements, lane_class_name: &str) -> gtk::Box {
    let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for rank in &achievements.ranks {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("dn-rank-card");
        let current = rank.level == achievements.level;
        if current {
            row.add_css_class("current");
            row.add_css_class(lane_class_name);
        } else if !rank.achieved {
            row.add_css_class("locked");
        }
        let level = gtk::Label::new(Some(&rank.level.to_string()));
        level.add_css_class("dn-rank-level");
        level.add_css_class("dn-mono");
        row.append(&level);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        let name_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name = gtk::Label::new(Some(&rank.rank));
        name.add_css_class("dn-name");
        name.add_css_class("dn-mono");
        name.set_xalign(0.0);
        name_row.append(&name);
        if current {
            let now = gtk::Label::new(Some("CURRENT"));
            now.add_css_class("dn-rank-now");
            now.add_css_class("dn-mono");
            name_row.append(&now);
        }
        text.append(&name_row);
        if !rank.description.is_empty() {
            let desc = gtk::Label::new(Some(&rank.description));
            desc.add_css_class("dn-muted");
            desc.set_wrap(true);
            desc.set_xalign(0.0);
            text.append(&desc);
        }
        row.append(&text);
        let xp = gtk::Box::new(gtk::Orientation::Vertical, 2);
        xp.set_halign(gtk::Align::End);
        let amount = gtk::Label::new(Some(&format!("{} XP", rank.min_xp)));
        amount.add_css_class("dn-mono");
        amount.set_xalign(1.0);
        xp.append(&amount);
        let state = gtk::Label::new(Some(if rank.achieved {
            "✓ Achieved"
        } else {
            "Requires XP"
        }));
        state.add_css_class("dn-mono");
        state.add_css_class(if rank.achieved {
            "dn-badge-done"
        } else {
            "dn-muted"
        });
        state.set_xalign(1.0);
        xp.append(&state);
        row.append(&xp);
        list.append(&row);
    }
    list
}

pub fn fill_hot_topics(box_: &gtk::Box, topics: &[HotTopic], sender: Sender<AppMsg>) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
    for topic in topics.iter().take(5) {
        box_.append(&hot_topic_row(topic, sender.clone()));
    }
}

fn hot_topic_row(topic: &HotTopic, sender: Sender<AppMsg>) -> gtk::Button {
    let row = gtk::Button::new();
    pointer(&row);
    row.add_css_class("flat");
    row.add_css_class("dn-hot-topic-row");
    row.set_tooltip_text(Some(&format!("Open {}", topic.name)));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.set_hexpand(true);
    let label = gtk::Label::new(Some(&topic.name));
    label.add_css_class("dn-hot-topic-name");
    label.set_xalign(0.0);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_hexpand(true);
    col.append(&label);
    if let Some(summary) = topic
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let brief = gtk::Label::new(Some(summary));
        brief.add_css_class("dn-hot-topic-summary");
        brief.add_css_class("dn-muted");
        brief.set_xalign(0.0);
        brief.set_ellipsize(pango::EllipsizeMode::End);
        brief.set_hexpand(true);
        col.append(&brief);
    }
    row.set_child(Some(&col));
    let id = topic.id.clone();
    row.connect_clicked(move |_| {
        sender.emit(AppMsg::OpenHeadline(id.clone()));
    });
    row
}

pub fn fill_live_following(box_: &gtk::Box, users: &[User], sender: Sender<AppMsg>) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
    for user in users.iter().filter(|user| user.is_live()).take(3) {
        box_.append(&live_following_row(user, sender.clone()));
    }
}

fn live_following_row(user: &User, sender: Sender<AppMsg>) -> gtk::Button {
    let row = gtk::Button::new();
    pointer(&row);
    row.add_css_class("flat");
    row.add_css_class("dn-live-row");
    row.set_tooltip_text(Some(&format!("Watch {} live", user.display_name())));
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    inner.set_valign(gtk::Align::Center);
    inner.append(&avatar_widget(Some(user), 28, false));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.set_hexpand(true);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    col.append(&name);
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-handle");
    handle.add_css_class("dn-mono");
    handle.set_xalign(0.0);
    handle.set_ellipsize(pango::EllipsizeMode::End);
    col.append(&handle);
    inner.append(&col);
    let arrow = gtk::Image::from_icon_name("dn-arrow-up-right-symbolic");
    arrow.set_pixel_size(16);
    arrow.add_css_class("dn-live-arrow");
    inner.append(&arrow);
    row.set_child(Some(&inner));
    if let Some(url) = user.live_url().map(str::to_owned) {
        row.connect_clicked(move |_| {
            sender.emit(AppMsg::OpenWeb(url.clone()));
        });
    }
    row
}

fn live_badge() -> gtk::Box {
    let badge = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    badge.add_css_class("dn-live-badge");
    badge.set_valign(gtk::Align::End);
    badge.set_halign(gtk::Align::Center);
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("dn-live-dot");
    badge.append(&dot);
    let label = gtk::Label::new(Some("LIVE"));
    label.add_css_class("dn-live-badge-label");
    badge.append(&label);
    badge
}

pub fn suggestion_candidates<'a>(
    users: &'a [User],
    me: Option<&str>,
    following: &HashSet<String>,
) -> Vec<&'a User> {
    users
        .iter()
        .filter(|user| {
            let name = user.username.trim();
            !name.is_empty()
                && me.is_none_or(|me| !me.eq_ignore_ascii_case(name))
                && !user.is_already_followed(following)
        })
        .take(3)
        .collect()
}

pub fn fill_suggestions(
    box_: &gtk::Box,
    users: &[User],
    me: Option<&str>,
    me_id: Option<String>,
    following: &HashSet<String>,
    user_card: Option<Rc<UserCard>>,
    sender: Sender<AppMsg>,
) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
    let shown = suggestion_candidates(users, me, following);
    if shown.is_empty() {
        let empty = gtk::Label::new(Some("No suggestions right now."));
        empty.add_css_class("dn-muted");
        empty.add_css_class("dn-mono");
        empty.set_xalign(0.0);
        empty.set_wrap(true);
        box_.append(&empty);
        return;
    }
    for user in shown {
        box_.append(&suggestion_row(
            user,
            sender.clone(),
            false,
            user_card.clone(),
            me_id.clone(),
        ));
    }
}

fn who_to_follow_in_log(ctx: &FeedCtx) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-who-log");
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.add_css_class("dn-rail");
    outer.append(&spacer);
    let inner = gtk::Box::new(gtk::Orientation::Vertical, 8);
    inner.add_css_class("dn-who-log-inner");
    inner.set_hexpand(true);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let title = gtk::Label::new(Some("$ who --should-i-follow"));
    title.add_css_class("dn-mono");
    title.add_css_class("dn-muted");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    header.append(&title);
    let refresh = gtk::Button::new();
    refresh.add_css_class("flat");
    refresh.add_css_class("dn-aside-icon");
    refresh.set_icon_name("dn-refresh-cw-symbolic");
    refresh.set_tooltip_text(Some("Suggest other people"));
    pointer(&refresh);
    let refresh_sender = ctx.sender.clone();
    refresh.connect_clicked(move |_| {
        refresh_sender.emit(AppMsg::RefreshSuggested);
    });
    header.append(&refresh);
    let more = gtk::MenuButton::new();
    more.add_css_class("flat");
    more.add_css_class("dn-aside-icon");
    more.set_icon_name("dn-ellipsis-symbolic");
    more.set_tooltip_text(Some("Who to follow options"));
    more.set_always_show_arrow(false);
    more.set_has_frame(false);
    let popover = gtk::Popover::new();
    popover.set_position(gtk::PositionType::Bottom);
    let hide = gtk::Button::new();
    hide.add_css_class("flat");
    hide.add_css_class("dn-aside-menu-item");
    let hide_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let hide_icon = gtk::Image::from_icon_name("dn-eye-off-symbolic");
    hide_icon.set_pixel_size(16);
    hide_row.append(&hide_icon);
    let hide_copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let hide_title = gtk::Label::new(Some("Don't show again"));
    hide_title.set_xalign(0.0);
    hide_copy.append(&hide_title);
    hide_row.append(&hide_copy);
    hide.set_child(Some(&hide_row));
    let hide_sender = ctx.sender.clone();
    let pop = popover.clone();
    hide.connect_clicked(move |_| {
        pop.popdown();
        hide_sender.emit(AppMsg::SetWhoToFollow(false));
    });
    popover.set_child(Some(&hide));
    more.set_popover(Some(&popover));
    header.append(&more);
    inner.append(&header);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list.add_css_class("dn-who-log-list");
    let shown = suggestion_candidates(&ctx.suggested, ctx.me_username.as_deref(), &ctx.following);
    if shown.is_empty() {
        let empty = gtk::Label::new(Some("No suggestions right now."));
        empty.add_css_class("dn-muted");
        empty.add_css_class("dn-mono");
        empty.set_xalign(0.0);
        empty.set_margin_top(8);
        empty.set_margin_bottom(8);
        empty.set_margin_start(12);
        list.append(&empty);
    } else {
        for user in shown {
            let item = suggestion_row(
                user,
                ctx.sender.clone(),
                true,
                ctx.user_card.clone(),
                ctx.me_id.clone(),
            );
            item.add_css_class("dn-who-log-item");
            list.append(&item);
        }
    }
    inner.append(&list);
    outer.append(&inner);
    row.set_child(Some(&outer));
    row
}

fn suggestion_row(
    user: &User,
    sender: Sender<AppMsg>,
    stacked: bool,
    user_card: Option<Rc<UserCard>>,
    me_id: Option<String>,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.add_css_class("dn-suggest-row");
    row.set_overflow(gtk::Overflow::Visible);
    let open = gtk::Button::new();
    pointer(&open);
    open.add_css_class("flat");
    open.set_overflow(gtk::Overflow::Visible);
    open.set_hexpand(true);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    inner.append(&avatar_widget(Some(user), 36, false));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    name.set_ellipsize(pango::EllipsizeMode::End);
    col.append(&name);
    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_row.append(&handle_dot(Some(user)));
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-handle");
    handle.set_xalign(0.0);
    handle_row.append(&handle);
    col.append(&handle_row);
    if stacked {
        if let Some(bio) = user.bio_line() {
            let line = gtk::Label::new(Some(bio));
            line.add_css_class("dn-muted");
            line.set_xalign(0.0);
            line.set_ellipsize(pango::EllipsizeMode::End);
            col.append(&line);
        }
        if let Some(reason) = user.suggestion_reason() {
            let line = gtk::Label::new(Some(&reason));
            line.add_css_class("dn-muted");
            line.add_css_class("dn-mono");
            line.set_xalign(0.0);
            line.set_ellipsize(pango::EllipsizeMode::End);
            col.append(&line);
        }
    }
    inner.append(&col);
    open.set_child(Some(&inner));
    if let Some(card) = &user_card {
        card.bind(&inner, user, sender.clone(), me_id);
    }
    let username = user.username.clone();
    let open_sender = sender.clone();
    open.connect_clicked(move |_| {
        open_sender.emit(AppMsg::OpenProfile(username.clone()));
    });
    row.append(&open);
    let following = user.is_followed.unwrap_or(false);
    let username = user.username.clone();
    let follow = icon_only_button(
        if following {
            "dn-user-minus-symbolic"
        } else {
            "dn-user-plus-symbolic"
        },
        if following { "Unfollow" } else { "Follow" },
        false,
    );
    if following {
        follow.add_css_class("dn-unfollow");
    }
    let follow_sender = sender.clone();
    let follow_name = username.clone();
    follow.connect_clicked(move |_| {
        follow_sender.emit(AppMsg::FollowUser(follow_name.clone(), !following));
    });
    row.append(&follow);
    let remove = icon_only_button("dn-x-symbolic", "Not interested", false);
    remove.connect_clicked(move |_| {
        sender.emit(AppMsg::DismissSuggested(username.clone()));
    });
    row.append(&remove);
    row
}

pub fn append_search(list: &gtk::ListBox, results: &SearchResults, latest: bool, ctx: &FeedCtx) {
    clear_list(list);
    let latest_commits;
    let commits: &[Commit] = if latest {
        latest_commits = commits_from_the_past_week(&results.commits, Utc::now());
        &latest_commits
    } else {
        &results.commits
    };
    if !latest && results.users.is_empty() && results.organizations.is_empty() && commits.is_empty()
    {
        list.append(&root_row("fatal: nothing matched."));
        return;
    }
    if !results.users.is_empty() {
        list.append(&section_row("People"));
        for user in &results.users {
            list.append(&search_user_row(user, ctx.sender.clone()));
        }
    }
    if !results.organizations.is_empty() {
        list.append(&section_row("Organizations"));
        for organization in &results.organizations {
            list.append(&search_org_row(organization, ctx.sender.clone()));
        }
    }
    if latest {
        list.append(&section_row("Latest commits · past week"));
        if commits.is_empty() {
            list.append(&root_row(
                "No matches from the past week. Try Most relevant for older matches, or search for another idea.",
            ));
            return;
        }
    } else if commits.is_empty() {
        return;
    } else {
        list.append(&section_row("Commits"));
    }
    let mut previous = None;
    let mut last_day = None;
    append_commits(
        list,
        commits,
        ctx,
        &mut previous,
        &mut last_day,
        None,
        None,
        0,
    );
}

/// Headline discussion: each commit ends on its own dot (web #1454).
pub fn append_headline(
    list: &gtk::ListBox,
    name: &str,
    summary: Option<&str>,
    commits: &[Commit],
    ctx: &FeedCtx,
) {
    clear_list(list);
    list.append(&headline_intro_row(name, summary));
    if commits.is_empty() {
        list.append(&root_row("No commits on this topic in the past week."));
        return;
    }
    let mut previous = None;
    let mut last_day = None;
    append_commits(
        list,
        commits,
        ctx,
        &mut previous,
        &mut last_day,
        None,
        None,
        0,
    );
}

fn headline_intro_row(name: &str, summary: Option<&str>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-headline-intro");
    let col = gtk::Box::new(gtk::Orientation::Vertical, 4);
    col.set_margin_top(8);
    col.set_margin_bottom(8);
    col.set_margin_start(12);
    col.set_margin_end(12);
    let title = gtk::Label::new(Some(name));
    title.add_css_class("dn-name");
    title.set_xalign(0.0);
    title.set_wrap(true);
    col.append(&title);
    if let Some(summary) = summary.map(str::trim).filter(|text| !text.is_empty()) {
        let brief = gtk::Label::new(Some(summary));
        brief.add_css_class("dn-muted");
        brief.set_xalign(0.0);
        brief.set_wrap(true);
        col.append(&brief);
    }
    row.set_child(Some(&col));
    row
}

/// Semantic search's Latest tab: matches from the past seven days, newest first.
pub fn commits_from_the_past_week(commits: &[Commit], now: DateTime<Utc>) -> Vec<Commit> {
    let since = now - ChronoDuration::days(7);
    let mut latest: Vec<Commit> = commits
        .iter()
        .filter(|commit| commit.created_at.is_some_and(|at| at >= since))
        .cloned()
        .collect();
    latest.sort_by_key(|left| std::cmp::Reverse(left.created_at));
    latest
}

fn section_row(title: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let label = gtk::Label::new(Some(title));
    label.add_css_class("dn-day");
    label.set_xalign(0.0);
    row.set_child(Some(&label));
    row
}

#[allow(clippy::too_many_arguments)]
pub fn fill_connections(
    list: &gtk::ListBox,
    kind: ConnectionsKind,
    users: &[User],
    organizations: &[Organization],
    orgs_expanded: bool,
    more_orgs: bool,
    star_count: i64,
    me: Option<&str>,
    own_profile: bool,
    me_id: Option<String>,
    user_card: Option<Rc<UserCard>>,
    sender: Sender<AppMsg>,
) {
    clear_list(list);
    if users.is_empty() && organizations.is_empty() {
        let (fatal, detail) = match kind {
            ConnectionsKind::Following => (
                "fatal: not following anyone yet",
                "When they follow developers, they show up here.",
            ),
            ConnectionsKind::Followers => (
                "fatal: no followers yet",
                "When people follow them, they show up here.",
            ),
            ConnectionsKind::Stargazers => (
                "fatal: no stars yet",
                "When someone stars this commit, they show up here.",
            ),
            ConnectionsKind::PastelGivers => (
                "fatal: no pastéis listed",
                "When someone gives this commit a pastel, they show up here.",
            ),
        };
        list.append(&empty_row(fatal, detail));
        if kind == ConnectionsKind::PastelGivers {
            list.append(&pastel_givers_summary_row(star_count));
        }
        return;
    }
    if kind == ConnectionsKind::Stargazers {
        list.append(&stargazers_summary_row(star_count.max(users.len() as i64)));
    }
    if kind == ConnectionsKind::PastelGivers {
        list.append(&pastel_givers_summary_row(star_count));
    }
    if kind == ConnectionsKind::Following && !organizations.is_empty() {
        list.append(&section_row("Organizations"));
        let visible = if orgs_expanded {
            organizations.len()
        } else {
            organizations.len().min(3)
        };
        for organization in &organizations[..visible] {
            list.append(&connection_org_row(organization, me, sender.clone()));
        }
        if !orgs_expanded && (organizations.len() > 3 || more_orgs) {
            let more = gtk::Button::with_label("Show more organizations");
            more.add_css_class("flat");
            more.add_css_class("dn-text-btn");
            pointer(&more);
            let more_sender = sender.clone();
            more.connect_clicked(move |_| more_sender.emit(AppMsg::ExpandConnectionOrgs));
            let row = gtk::ListBoxRow::new();
            row.set_activatable(false);
            row.set_child(Some(&more));
            list.append(&row);
        }
        if !users.is_empty() {
            list.append(&section_row("People"));
        }
    }
    for user in users {
        list.append(&connection_user_row(
            user,
            me,
            me_id.clone(),
            kind,
            own_profile,
            user_card.clone(),
            sender.clone(),
        ));
    }
}

pub fn shows_follows_you_chip(kind: ConnectionsKind, own_profile: bool, follows_you: bool) -> bool {
    if !follows_you {
        return false;
    }
    match kind {
        // Following lists always show the chip (including your own).
        ConnectionsKind::Following => true,
        // Followers lists only when looking at someone else (matches the web).
        ConnectionsKind::Followers => !own_profile,
        ConnectionsKind::Stargazers | ConnectionsKind::PastelGivers => false,
    }
}

fn stargazers_summary_row(count: i64) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-stargazers-summary");
    let label = gtk::Label::new(Some(&if count == 1 {
        "1 person starred this commit.".into()
    } else {
        format!("{count} people starred this commit.")
    }));
    label.add_css_class("dn-muted");
    label.set_xalign(0.0);
    label.set_wrap(true);
    row.set_child(Some(&label));
    row
}

pub fn stargazers_error_row(sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 8);
    col.add_css_class("dn-empty");
    let fatal = gtk::Label::new(Some("fatal: could not load stars"));
    fatal.add_css_class("dn-empty-fatal");
    fatal.set_xalign(0.0);
    col.append(&fatal);
    let retry = gtk::Button::with_label("Try again");
    retry.add_css_class("flat");
    retry.add_css_class("dn-text-btn");
    retry.set_halign(gtk::Align::Start);
    pointer(&retry);
    retry.connect_clicked(move |_| sender.emit(AppMsg::RetryStargazers));
    col.append(&retry);
    row.set_child(Some(&col));
    row
}

fn pastel_givers_summary_row(count: i64) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-stargazers-summary");
    let label = gtk::Label::new(Some(&if count == 1 {
        "This commit got 1 pastel.".into()
    } else {
        format!("This commit got {count} pastéis.")
    }));
    label.add_css_class("dn-muted");
    label.set_xalign(0.0);
    label.set_wrap(true);
    row.set_child(Some(&label));
    row
}

pub fn pastel_givers_unlisted_row(count: i64) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-stargazers-summary");
    let label = gtk::Label::new(Some(&format!("+{count} more from people not listed")));
    label.add_css_class("dn-muted");
    label.set_xalign(0.0);
    label.set_wrap(true);
    row.set_child(Some(&label));
    row
}

pub fn pastel_givers_error_row(sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 8);
    col.add_css_class("dn-empty");
    let fatal = gtk::Label::new(Some("fatal: could not load pastéis"));
    fatal.add_css_class("dn-empty-fatal");
    fatal.set_xalign(0.0);
    col.append(&fatal);
    let retry = gtk::Button::with_label("Try again");
    retry.add_css_class("flat");
    retry.add_css_class("dn-text-btn");
    retry.set_halign(gtk::Align::Start);
    pointer(&retry);
    retry.connect_clicked(move |_| sender.emit(AppMsg::RetryPastelGivers));
    col.append(&retry);
    row.set_child(Some(&col));
    row
}

fn connection_user_row(
    user: &User,
    me: Option<&str>,
    me_id: Option<String>,
    kind: ConnectionsKind,
    own_profile: bool,
    user_card: Option<Rc<UserCard>>,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(true);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.add_css_class("dn-search-user");
    inner.add_css_class("dn-connection-row");
    inner.append(&avatar_widget(Some(user), 40, true));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.set_hexpand(true);
    let identity = gtk::Box::new(gtk::Orientation::Vertical, 2);
    identity.set_hexpand(true);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    name.set_tooltip_text(Some(user.display_name()));
    identity.append(&name);
    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_row.append(&handle_dot(Some(user)));
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-handle");
    handle.set_tooltip_text(Some(&format!("@{}", user.username)));
    handle_row.append(&handle);
    if shows_follows_you_chip(kind, own_profile, user.follows_you.unwrap_or(false)) {
        let chip = gtk::Label::new(Some("Follows you"));
        chip.add_css_class("dn-profile-chip");
        handle_row.append(&chip);
    }
    identity.append(&handle_row);
    if kind == ConnectionsKind::Stargazers || kind == ConnectionsKind::PastelGivers {
        if let Some(card) = &user_card {
            card.bind(&identity, user, sender.clone(), me_id);
        }
    }
    col.append(&identity);
    inner.append(&col);
    if kind == ConnectionsKind::PastelGivers {
        let given = user.pasteis.unwrap_or(0);
        let tally = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        tally.append(&pastel_icon(16));
        let amount = gtk::Label::new(Some(&given.to_string()));
        amount.add_css_class("dn-muted");
        tally.append(&amount);
        tally.set_tooltip_text(Some(&if given == 1 {
            "1 pastel".into()
        } else {
            format!("{given} pastéis")
        }));
        inner.append(&tally);
    }
    let own = me.is_some_and(|me| me.eq_ignore_ascii_case(&user.username));
    if !own && me.is_some() {
        let following = user.is_followed_by_me();
        let label = preview_follow_label(following, user.follows_you.unwrap_or(false));
        let follow = gtk::Button::with_label(label);
        follow.add_css_class("dn-follow-btn");
        pointer(&follow);
        if following {
            follow.add_css_class("dn-outline-btn");
            follow.add_css_class("dn-unfollow");
            let button = follow.clone();
            let hover = gtk::EventControllerMotion::new();
            hover.connect_enter(move |_, _, _| button.set_label("Unfollow"));
            let button = follow.clone();
            hover.connect_leave(move |_| button.set_label("Following"));
            follow.add_controller(hover);
        } else {
            follow.add_css_class("suggested-action");
        }
        let username = user.username.clone();
        let follow_sender = sender.clone();
        follow.connect_clicked(move |_| {
            follow_sender.emit(AppMsg::FollowUser(username.clone(), !following));
        });
        inner.append(&follow);
    }
    row.set_child(Some(&inner));
    let username = user.username.clone();
    row.connect_activate(move |_| {
        sender.emit(AppMsg::OpenProfile(username.clone()));
    });
    row
}

fn connection_org_row(
    organization: &Organization,
    me: Option<&str>,
    sender: Sender<AppMsg>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(true);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.add_css_class("dn-search-user");
    inner.add_css_class("dn-connection-row");
    inner.append(&org_avatar_widget(organization, 40, true));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.set_hexpand(true);
    let name = gtk::Label::new(Some(organization.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    col.append(&name);
    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_row.append(&org_handle_dot(organization));
    let handle = gtk::Label::new(Some(&format!("@{}", organization.handle)));
    handle.add_css_class("dn-handle");
    handle_row.append(&handle);
    let kind = gtk::Label::new(Some("Organization"));
    kind.add_css_class("dn-org-chip");
    handle_row.append(&kind);
    col.append(&handle_row);
    inner.append(&col);
    if me.is_some() {
        let following = organization.is_following;
        let follow = gtk::Button::with_label(if following { "Following" } else { "Follow" });
        follow.add_css_class("dn-follow-btn");
        pointer(&follow);
        if following {
            follow.add_css_class("dn-outline-btn");
            follow.add_css_class("dn-unfollow");
            let button = follow.clone();
            let hover = gtk::EventControllerMotion::new();
            hover.connect_enter(move |_, _, _| button.set_label("Unfollow"));
            let button = follow.clone();
            hover.connect_leave(move |_| button.set_label("Following"));
            follow.add_controller(hover);
        } else {
            follow.add_css_class("suggested-action");
        }
        let handle = organization.handle.clone();
        let follow_sender = sender.clone();
        follow.connect_clicked(move |_| {
            follow_sender.emit(AppMsg::FollowOrganization(handle.clone(), !following));
        });
        inner.append(&follow);
    }
    row.set_child(Some(&inner));
    let handle = organization.handle.clone();
    row.connect_activate(move |_| {
        sender.emit(AppMsg::OpenOrganization(handle.clone()));
    });
    row
}

fn search_org_row(organization: &Organization, sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(true);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.add_css_class("dn-search-user");
    inner.append(&org_avatar_widget(organization, 40, true));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let name = gtk::Label::new(Some(organization.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    col.append(&name);
    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_row.append(&org_handle_dot(organization));
    let handle = gtk::Label::new(Some(&format!("@{}", organization.handle)));
    handle.add_css_class("dn-handle");
    handle_row.append(&handle);
    let kind = gtk::Label::new(Some("Organization"));
    kind.add_css_class("dn-org-chip");
    handle_row.append(&kind);
    col.append(&handle_row);
    inner.append(&col);
    row.set_child(Some(&inner));
    let handle = organization.handle.clone();
    row.connect_activate(move |_| {
        sender.emit(AppMsg::OpenOrganization(handle.clone()));
    });
    row
}

fn search_user_row(user: &User, sender: Sender<AppMsg>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(true);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.add_css_class("dn-search-user");
    inner.append(&avatar_widget(Some(user), 40, true));
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let name = gtk::Label::new(Some(user.display_name()));
    name.add_css_class("dn-name");
    name.set_xalign(0.0);
    col.append(&name);
    let handle_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    handle_row.append(&handle_dot(Some(user)));
    let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
    handle.add_css_class("dn-handle");
    handle_row.append(&handle);
    col.append(&handle_row);
    inner.append(&col);
    row.set_child(Some(&inner));
    let username = user.username.clone();
    row.connect_activate(move |_| {
        sender.emit(AppMsg::OpenProfile(username.clone()));
    });
    row
}

pub fn adw_is_dark() -> bool {
    adw::StyleManager::default().is_dark()
}

pub fn mime_for(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

pub fn read_upload(path: &std::path::Path) -> Option<Upload> {
    let data = std::fs::read(path).ok()?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image.jpg");
    upload_from_bytes(&data, filename)
}

pub fn read_upload_file(file: &gtk::gio::File) -> Option<Upload> {
    if let Some(path) = file.path() {
        if let Some(upload) = read_upload(&path) {
            return Some(upload);
        }
    }
    let (bytes, _) = file.load_bytes(gtk::gio::Cancellable::NONE).ok()?;
    let filename = file
        .basename()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image.jpg".into());
    upload_from_bytes(bytes.as_ref(), &filename)
}

fn upload_from_bytes(data: &[u8], filename: &str) -> Option<Upload> {
    if data.is_empty() || data.len() > 10 * 1024 * 1024 {
        return None;
    }
    Some(Upload {
        mime_type: mime_for(filename).to_owned(),
        filename: filename.to_owned(),
        data: data.to_vec(),
    })
}

pub fn fill_attach_previews(
    host: &gtk::Box,
    images: &[Upload],
    sender: Sender<AppMsg>,
    remote: bool,
) {
    while let Some(child) = host.first_child() {
        host.remove(&child);
    }
    host.set_visible(!images.is_empty());
    for (index, upload) in images.iter().enumerate() {
        let overlay = gtk::Overlay::new();
        overlay.add_css_class("dn-attach-thumb");
        overlay.set_overflow(gtk::Overflow::Hidden);
        overlay.set_size_request(80, 80);
        overlay.set_valign(gtk::Align::Start);
        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::Cover);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.set_size_request(80, 80);
        images::bind_bytes(&picture, &upload.data);
        overlay.set_child(Some(&picture));
        let remove = gtk::Button::from_icon_name("dn-x-symbolic");
        pointer(&remove);
        remove.add_css_class("flat");
        remove.add_css_class("circular");
        remove.add_css_class("dn-attach-remove");
        remove.set_halign(gtk::Align::End);
        remove.set_valign(gtk::Align::Start);
        remove.set_margin_top(4);
        remove.set_margin_end(4);
        remove.set_tooltip_text(Some(&format!("Remove image {}", index + 1)));
        let sender = sender.clone();
        remove.connect_clicked(move |_| {
            sender.emit(if remote {
                AppMsg::RemoveRemoteImage(index)
            } else {
                AppMsg::RemoveComposerImage(index)
            });
        });
        overlay.add_overlay(&remove);
        host.append(&overlay);
    }
}

pub fn notify(id: &str, title: &str, body: &str) {
    let notification = gio_notification(title, body);
    relm4::main_application().send_notification(Some(id), &notification);
}

pub fn badge_text(count: i64) -> String {
    if count > 99 {
        "99+".into()
    } else {
        count.to_string()
    }
}

const SOUND_COOLDOWN: Duration = Duration::from_secs(10);
static LAST_SOUND: Mutex<Option<Instant>> = Mutex::new(None);

pub fn play_notification_sound() {
    let mut last = match LAST_SOUND.lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };
    if last.is_some_and(|at| at.elapsed() < SOUND_COOLDOWN) {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    spawn_notification_sound();
}

fn spawn_notification_sound() {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("afplay")
            .arg("/System/Library/Sounds/Purr.aiff")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    spawn_linux_notification_sound();
}

#[cfg(not(target_os = "macos"))]
fn spawn_linux_notification_sound() {
    if Command::new("canberra-gtk-play")
        .args(["-i", "message-new-instant"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
    {
        return;
    }
    const PATHS: &[&str] = &[
        "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
        "/usr/share/sounds/freedesktop/stereo/message-new-instant.ogg",
        "/usr/share/sounds/freedesktop/stereo/bell.oga",
    ];
    let Some(path) = PATHS
        .iter()
        .copied()
        .find(|candidate| Path::new(candidate).is_file())
    else {
        return;
    };
    for player in ["pw-play", "paplay", "ogg123"] {
        if Command::new(player)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

fn gio_notification(title: &str, body: &str) -> gtk::gio::Notification {
    let n = gtk::gio::Notification::new(title);
    n.set_body(Some(body));
    n
}

pub fn clear_list(list: &gtk::ListBox) {
    clear_feed_hover(list);
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}

pub fn pin_log_composer(list: &gtk::ListBox, composer: &gtk::Box) {
    unparent(composer);
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.add_css_class("dn-commit-row");
    row.add_css_class("dn-log-composer-row");
    row.set_child(Some(composer));
    row.set_visible(composer.is_visible());
    list.prepend(&row);
}

pub fn pin_profile_hero(list: &gtk::ListBox, hero: &gtk::Box) {
    detach_from_list_row(hero);
    hero.set_hexpand(true);
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.add_css_class("dn-profile-hero-row");
    row.set_child(Some(hero));
    list.prepend(&row);
}

pub fn reset_profile_list(list: &gtk::ListBox, hero: &gtk::Box) {
    detach_from_list_row(hero);
    clear_list(list);
    pin_profile_hero(list, hero);
}

pub fn detach_from_list_row(widget: &impl IsA<gtk::Widget>) {
    let widget = widget.upcast_ref::<gtk::Widget>();
    let row = {
        let mut parent = widget.parent();
        loop {
            match parent {
                Some(node) => {
                    if let Ok(row) = node.clone().downcast::<gtk::ListBoxRow>() {
                        break Some(row);
                    }
                    parent = node.parent();
                }
                None => break None,
            }
        }
    };
    unparent(widget);
    if let Some(row) = row {
        if let Some(list) = row.parent().and_then(|p| p.downcast::<gtk::ListBox>().ok()) {
            list.remove(&row);
        }
    }
}

pub fn reset_log_list(list: &gtk::ListBox, composer: &gtk::Box) {
    unparent(composer);
    clear_list(list);
    pin_log_composer(list, composer);
}

pub fn who_to_follow_index(count: usize) -> Option<usize> {
    if count == 0 {
        None
    } else {
        Some(count.min(5) - 1)
    }
}

#[allow(clippy::too_many_arguments)]
/// Let the main loop answer compositor pings while building a long feed, so the
/// desktop does not offer "Wait / Force Quit" during API-driven paints.
pub fn pump_ui() {
    let ctx = glib::MainContext::default();
    while ctx.pending() {
        ctx.iteration(false);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn append_commits(
    list: &gtk::ListBox,
    commits: &[Commit],
    ctx: &FeedCtx,
    previous_lane: &mut Option<String>,
    last_day: &mut Option<String>,
    first_seen_id: Option<&str>,
    threads: Option<&ThreadState<'_>>,
    offset: usize,
) {
    let dark = adw_is_dark();
    let gray = if dark { "#36363a" } else { "#d3d7dd" };
    let mut join = ctx.join_staged && previous_lane.is_none();
    for (index, commit) in commits.iter().enumerate() {
        if first_seen_id == Some(commit.id.as_str()) {
            list.append(&last_visit_marker(
                if join {
                    Some(gray)
                } else {
                    previous_lane.as_deref()
                },
                ctx.connected || join,
                join,
            ));
        }
        if let Some(created) = commit.created_at {
            let key = day_key(created);
            if last_day.as_ref() != Some(&key) {
                list.append(&day_marker(
                    &day_label(created),
                    if join {
                        Some(gray)
                    } else {
                        previous_lane.as_deref()
                    },
                    ctx.connected || join,
                    join,
                ));
                *last_day = Some(key);
            }
        }
        let replies_below = threads.is_some_and(|threads| thread_open(commit, threads, 0));
        list.append(&commit_row(
            commit,
            previous_lane.as_deref(),
            ctx,
            CommitChrome {
                connected: ctx.connected,
                terminator: !ctx.connected,
                dashed_in: join,
                spine: replies_below,
                ..CommitChrome::default()
            },
            Some(commit.id.as_str()),
        ));
        join = false;
        if let Some(threads) = threads {
            append_open_thread(list, commit, threads, ctx, 0, &commit.id);
        }
        *previous_lane = Some(lane_color(commit.author.as_ref(), dark));
        if ctx.who_to_follow_after == Some(offset + index) {
            list.append(&who_to_follow_in_log(ctx));
        }
        if index % 4 == 3 {
            pump_ui();
        }
    }
}

/// Distance from the bottom that still counts as following the latest message.
pub const THREAD_END_SLACK: f64 = 48.0;

pub fn adjustment_end(lower: f64, upper: f64, page_size: f64) -> f64 {
    (upper - page_size).max(lower)
}

pub fn near_adjustment_end(value: f64, upper: f64, page_size: f64, slack: f64) -> bool {
    upper - value - page_size < slack
}

pub fn scroll_to_end(scroll: &gtk::ScrolledWindow) {
    let adj = scroll.vadjustment();
    adj.set_value(adjustment_end(adj.lower(), adj.upper(), adj.page_size()));
}

const MIN_GLIDE_MS: f64 = 180.0;
const MAX_GLIDE_MS: f64 = 500.0;
/// How many newer messages must sit below the viewport before "Back to present" appears.
pub const PRESENT_MESSAGE_THRESHOLD: usize = 25;

/// Scroll offset for a glide back to the present (`progress` from 0 to 1, eased out).
pub fn present_offset(start: f64, progress: f64) -> f64 {
    let clamped = progress.clamp(0.0, 1.0);
    let value = start * (1.0 - clamped).powi(3);
    if value.abs() < f64::EPSILON {
        0.0
    } else {
        value
    }
}

/// Duration grows with the square root of distance, then stops.
pub fn glide_duration(distance: f64) -> f64 {
    (MIN_GLIDE_MS + distance.abs().sqrt() * 2.5).min(MAX_GLIDE_MS)
}

/// Reselecting a log eases back to the top. Matches the website's log scroll.
pub fn log_top_duration_ms(distance: f64) -> f64 {
    (250.0 + distance.abs().sqrt() * 5.0).min(800.0)
}

fn message_rows(list: &gtk::ListBox) -> Vec<gtk::ListBoxRow> {
    let mut rows = Vec::new();
    let mut child = list.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Ok(row) = widget.downcast::<gtk::ListBoxRow>() {
            if row.widget_name().starts_with("dn-msg-") {
                rows.push(row);
            }
        }
    }
    rows
}

/// True when at least [`PRESENT_MESSAGE_THRESHOLD`] newer messages sit below the viewport.
pub fn is_behind_latest(scroll: &gtk::ScrolledWindow, list: &gtk::ListBox) -> bool {
    let rows = message_rows(list);
    if rows.len() < PRESENT_MESSAGE_THRESHOLD {
        return false;
    }
    let Some(boundary) = rows.get(rows.len() - PRESENT_MESSAGE_THRESHOLD) else {
        return false;
    };
    let Some(bounds) = boundary.compute_bounds(scroll) else {
        return false;
    };
    f64::from(bounds.y()) >= f64::from(scroll.height())
}

/// Glide the scroller to the latest message. Respects reduced motion.
pub fn glide_to_present(scroll: &gtk::ScrolledWindow, on_done: impl Fn() + 'static) {
    let adj = scroll.vadjustment();
    let start = adj.value();
    let target = adjustment_end(adj.lower(), adj.upper(), adj.page_size());
    let distance = target - start;
    if distance.abs() < 1.0 {
        on_done();
        return;
    }
    let reduced =
        gtk::Settings::default().is_some_and(|settings| !settings.is_gtk_enable_animations());
    if reduced {
        adj.set_value(target);
        on_done();
        return;
    }
    let duration = glide_duration(distance);
    let started = std::time::Instant::now();
    let scroll = scroll.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
        let progress = (started.elapsed().as_secs_f64() / (duration / 1000.0)).min(1.0);
        let adj = scroll.vadjustment();
        let end = adjustment_end(adj.lower(), adj.upper(), adj.page_size());
        // Animate from the captured start toward the live end (content can grow).
        let value = end - present_offset(end - start, progress);
        adj.set_value(value);
        if progress >= 1.0 {
            adj.set_value(end);
            on_done();
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

pub fn back_to_present_button() -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("dn-back-to-present");
    button.set_halign(gtk::Align::Center);
    button.set_valign(gtk::Align::End);
    button.set_can_focus(true);
    button.set_tooltip_text(Some("Back to present"));
    button.set_visible(false);
    pointer(&button);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_halign(gtk::Align::Center);
    row.append(&named_icon("dn-arrow-down-symbolic", 14));
    let label = gtk::Label::new(Some("Back to present"));
    row.append(&label);
    button.set_child(Some(&row));
    button
}

/// Keep a conversation pinned to the latest message until the user scrolls away.
pub fn bind_follow_end(scroll: &gtk::ScrolledWindow, follow: Rc<Cell<bool>>) {
    let adj = scroll.vadjustment();
    adj.connect_changed({
        let follow = follow.clone();
        move |adj| {
            if !follow.get() {
                return;
            }
            let target = adjustment_end(adj.lower(), adj.upper(), adj.page_size());
            if (adj.value() - target).abs() > 1.0 {
                adj.set_value(target);
            }
        }
    });
    adj.connect_value_changed(move |adj| {
        follow.set(near_adjustment_end(
            adj.value(),
            adj.upper(),
            adj.page_size(),
            THREAD_END_SLACK,
        ));
    });
}

/// Show "Back to present" when the user has scrolled at least 25 messages behind the latest.
pub fn bind_back_to_present(
    scroll: &gtk::ScrolledWindow,
    list: &gtk::ListBox,
    follow: Rc<Cell<bool>>,
    button: &gtk::Button,
) {
    let refresh = {
        let scroll = scroll.clone();
        let list = list.clone();
        let button = button.clone();
        Rc::new(move || {
            let behind = is_behind_latest(&scroll, &list);
            button.set_visible(behind);
        })
    };
    let adj = scroll.vadjustment();
    adj.connect_changed({
        let refresh = refresh.clone();
        move |_| refresh()
    });
    adj.connect_value_changed({
        let refresh = refresh.clone();
        move |_| refresh()
    });
    list.connect_map({
        let refresh = refresh.clone();
        move |_| refresh()
    });
    button.connect_clicked({
        let scroll = scroll.clone();
        let follow = follow.clone();
        let button = button.clone();
        move |_| {
            follow.set(true);
            button.set_sensitive(false);
            let button = button.clone();
            glide_to_present(&scroll, move || {
                button.set_sensitive(true);
                button.set_visible(false);
            });
        }
    });
}

pub fn enclosing_scroll(widget: &impl IsA<gtk::Widget>) -> Option<gtk::ScrolledWindow> {
    let mut current = widget.upcast_ref::<gtk::Widget>().parent()?;
    loop {
        if let Ok(scroll) = current.clone().downcast::<gtk::ScrolledWindow>() {
            return Some(scroll);
        }
        current = current.parent()?;
    }
}

pub fn unparent(widget: &impl IsA<gtk::Widget>) {
    let widget = widget.upcast_ref::<gtk::Widget>();
    let Some(parent) = widget.parent() else {
        return;
    };
    if let Ok(box_) = parent.clone().downcast::<gtk::Box>() {
        box_.remove(widget);
    } else if let Ok(row) = parent.clone().downcast::<gtk::ListBoxRow>() {
        row.set_child(None::<&gtk::Widget>);
    } else if let Ok(scroll) = parent.clone().downcast::<gtk::ScrolledWindow>() {
        scroll.set_child(None::<&gtk::Widget>);
    } else {
        widget.unparent();
    }
}

const MAX_POLL_OPTIONS: usize = 4;
const POLL_DURATIONS: &[(i64, &str)] = &[
    (60, "1 hour"),
    (1440, "1 day"),
    (4320, "3 days"),
    (10080, "7 days"),
];
const DEFAULT_POLL_DURATION: u32 = 1;
const MAX_SCHEDULE_DAYS: i64 = 30;

pub struct PollComposer {
    pub root: gtk::Box,
    options: gtk::Box,
    entries: Rc<RefCell<Vec<gtk::Entry>>>,
    duration: gtk::DropDown,
    add: gtk::Button,
}

impl PollComposer {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("dn-poll-editor");
        let options = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let entries = Rc::new(RefCell::new(vec![poll_entry(0), poll_entry(1)]));
        let labels: Vec<&str> = POLL_DURATIONS.iter().map(|(_, label)| *label).collect();
        let duration = gtk::DropDown::from_strings(&labels);
        duration.set_selected(DEFAULT_POLL_DURATION);
        duration.set_valign(gtk::Align::Center);
        let add = gtk::Button::new();
        pointer(&add);
        add.add_css_class("flat");
        add.add_css_class("dn-poll-add");
        add.set_halign(gtk::Align::Start);
        let add_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        add_inner.append(&named_icon("dn-plus-symbolic", 16));
        add_inner.append(&gtk::Label::new(Some("Add option")));
        add.set_child(Some(&add_inner));
        refresh_poll_options(&options, &entries, &add);
        add.connect_clicked({
            let options = options.clone();
            let entries = entries.clone();
            let add = add.clone();
            move |_| {
                let mut list = entries.borrow_mut();
                if list.len() >= MAX_POLL_OPTIONS {
                    return;
                }
                let index = list.len();
                list.push(poll_entry(index));
                drop(list);
                refresh_poll_options(&options, &entries, &add);
                if let Some(entry) = entries.borrow().last() {
                    entry.grab_focus();
                }
            }
        });
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.add_css_class("dn-poll-footer");
        let length = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        length.set_valign(gtk::Align::Center);
        length.set_hexpand(true);
        let length_label = gtk::Label::new(Some("Poll length"));
        length_label.add_css_class("dn-muted");
        length.append(&length_label);
        length.append(&duration);
        footer.append(&length);
        let remove = gtk::Button::with_label("Remove poll");
        pointer(&remove);
        remove.add_css_class("flat");
        remove.add_css_class("dn-poll-remove");
        remove.connect_clicked(move |_| sender.emit(AppMsg::RemovePoll));
        footer.append(&remove);
        root.append(&options);
        root.append(&add);
        root.append(&footer);
        Self {
            root,
            options,
            entries,
            duration,
            add,
        }
    }

    pub fn reset(&self) {
        *self.entries.borrow_mut() = vec![poll_entry(0), poll_entry(1)];
        self.duration.set_selected(DEFAULT_POLL_DURATION);
        refresh_poll_options(&self.options, &self.entries, &self.add);
    }

    pub fn draft(&self) -> Option<(Vec<String>, i64)> {
        let options: Vec<String> = self
            .entries
            .borrow()
            .iter()
            .map(|entry| entry.text().trim().to_string())
            .collect();
        if options.len() < 2 || options.iter().any(String::is_empty) {
            return None;
        }
        let duration = POLL_DURATIONS
            .get(self.duration.selected() as usize)
            .map(|(minutes, _)| *minutes)
            .unwrap_or(1440);
        Some((options, duration))
    }
}

fn poll_entry(index: usize) -> gtk::Entry {
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some(&format!("Option {}", index + 1)));
    entry.set_max_length(50);
    entry.set_hexpand(true);
    entry
}

fn refresh_poll_options(
    options: &gtk::Box,
    entries: &Rc<RefCell<Vec<gtk::Entry>>>,
    add: &gtk::Button,
) {
    while let Some(child) = options.first_child() {
        options.remove(&child);
    }
    let list = entries.borrow();
    for (index, entry) in list.iter().enumerate() {
        entry.set_placeholder_text(Some(&format!("Option {}", index + 1)));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(entry);
        if index >= 2 {
            let remove = gtk::Button::from_icon_name("dn-x-symbolic");
            pointer(&remove);
            remove.add_css_class("flat");
            remove.add_css_class("dn-composer-icon");
            remove.set_tooltip_text(Some("Remove option"));
            let options = options.clone();
            let entries = entries.clone();
            let add = add.clone();
            remove.connect_clicked(move |_| {
                let mut list = entries.borrow_mut();
                if index < list.len() {
                    list.remove(index);
                }
                drop(list);
                refresh_poll_options(&options, &entries, &add);
            });
            row.append(&remove);
        }
        options.append(&row);
    }
    add.set_visible(list.len() < MAX_POLL_OPTIONS);
}

pub struct ScheduleCard {
    pub root: gtk::Box,
    calendar: gtk::Calendar,
    hour: gtk::DropDown,
    minute: gtk::DropDown,
}

impl ScheduleCard {
    pub fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.add_css_class("dn-schedule-card");
        let title = gtk::Label::new(Some("Submit at"));
        title.set_xalign(0.0);
        title.add_css_class("dn-aside-title");
        root.append(&title);
        let calendar = gtk::Calendar::new();
        calendar.set_halign(gtk::Align::Fill);
        root.append(&calendar);
        let time = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        time.set_halign(gtk::Align::Fill);
        let hours: Vec<String> = (0..24).map(|hour| format!("{hour:02}")).collect();
        let hour_refs: Vec<&str> = hours.iter().map(String::as_str).collect();
        let hour = gtk::DropDown::from_strings(&hour_refs);
        hour.set_hexpand(true);
        hour.set_tooltip_text(Some("Hour"));
        let minutes: Vec<String> = (0..12).map(|index| format!("{:02}", index * 5)).collect();
        let minute_refs: Vec<&str> = minutes.iter().map(String::as_str).collect();
        let minute = gtk::DropDown::from_strings(&minute_refs);
        minute.set_hexpand(true);
        minute.set_tooltip_text(Some("Minute"));
        time.append(&hour);
        let colon = gtk::Label::new(Some(":"));
        colon.add_css_class("dn-muted");
        time.append(&colon);
        time.append(&minute);
        root.append(&time);
        let help = gtk::Label::new(Some(&schedule_help()));
        help.add_css_class("dn-muted");
        help.set_wrap(true);
        help.set_xalign(0.0);
        root.append(&help);
        let card = Self {
            root,
            calendar,
            hour,
            minute,
        };
        card.reset();
        card.calendar.connect_day_selected(|calendar| {
            clamp_calendar(calendar);
        });
        card
    }

    pub fn reset(&self) {
        let now = Local::now();
        let start = now.date_naive();
        select_calendar(&self.calendar, start);
        let next_hour = (now.hour() + 1).min(23);
        self.hour.set_selected(next_hour);
        self.minute.set_selected(0);
    }

    pub fn rfc3339(&self) -> Result<String, &'static str> {
        clamp_calendar(&self.calendar);
        let Some(date) = calendar_date(&self.calendar) else {
            return Err("fatal: pick a date and time");
        };
        let hour = self.hour.selected();
        let minute = self.minute.selected().saturating_mul(5);
        if hour > 23 || minute > 55 {
            return Err("fatal: pick a date and time");
        }
        let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
            return Err("fatal: pick a date and time");
        };
        let Some(local) = Local.from_local_datetime(&naive).single() else {
            return Err("fatal: that time does not exist in your timezone");
        };
        let now = Local::now();
        if local <= now {
            return Err("fatal: pick a time in the future");
        }
        let last = now + ChronoDuration::days(MAX_SCHEDULE_DAYS);
        if local > last {
            return Err("fatal: schedule within 30 days");
        }
        Ok(local.to_rfc3339())
    }
}

fn schedule_help() -> String {
    let zone = local_timezone().unwrap_or_else(|| "local time".into());
    format!(
        "{zone}. Within 30 days. Private until submitted; then submitted for review, not published automatically."
    )
}

fn calendar_date(calendar: &gtk::Calendar) -> Option<NaiveDate> {
    let date = calendar.date();
    NaiveDate::from_ymd_opt(
        date.year(),
        u32::try_from(date.month()).ok()?,
        u32::try_from(date.day_of_month()).ok()?,
    )
}

fn select_calendar(calendar: &gtk::Calendar, date: NaiveDate) {
    if let Ok(dt) = glib::DateTime::from_local(
        date.year(),
        date.month() as i32,
        date.day() as i32,
        12,
        0,
        0.0,
    ) {
        calendar.select_day(&dt);
    }
}

fn clamp_calendar(calendar: &gtk::Calendar) {
    let today = Local::now().date_naive();
    let last = today + ChronoDuration::days(MAX_SCHEDULE_DAYS);
    let Some(date) = calendar_date(calendar) else {
        return;
    };
    if date < today {
        select_calendar(calendar, today);
    } else if date > last {
        select_calendar(calendar, last);
    }
}

pub fn inline_reply_box(view: &gtk::TextView, sender: Sender<AppMsg>) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.add_css_class("dn-inline-reply");
    box_.add_css_class("dn-composer");
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_min_content_height(56);
    scroll.set_max_content_height(120);
    scroll.set_hexpand(true);
    scroll.add_css_class("dn-composer-input");
    scroll.set_child(Some(view));
    box_.append(&scroll);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    pointer(&cancel);
    let cancel_sender = sender.clone();
    cancel.connect_clicked(move |_| cancel_sender.emit(AppMsg::CancelReply));
    actions.append(&cancel);
    let submit = gtk::Button::with_label("Reply");
    submit.add_css_class("suggested-action");
    pointer(&submit);
    submit.connect_clicked(move |_| sender.emit(AppMsg::SubmitReply));
    actions.append(&submit);
    box_.append(&actions);
    box_
}

fn reply_composer_row(composer: &gtk::Box, depth: u8) -> gtk::ListBoxRow {
    unparent(composer);
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-commit-row");
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_size_request(reply_content_offset(depth.min(MAX_THREAD_DEPTH)), 1);
    outer.append(&spacer);
    composer.set_hexpand(true);
    outer.append(composer);
    row.set_child(Some(&outer));
    row
}

fn append_open_thread(
    list: &gtk::ListBox,
    commit: &Commit,
    threads: &ThreadState<'_>,
    ctx: &FeedCtx,
    depth: u8,
    thread_root: &str,
) {
    let expanded = threads.expanded.contains(&commit.id);
    match threads.nested.get(&commit.id) {
        Some(children) => {
            let shown = visible_replies(children, expanded, depth);
            if !shown.is_empty() {
                append_nested(
                    list,
                    shown,
                    threads,
                    ctx,
                    depth.saturating_add(1),
                    &lane_color(commit.author.as_ref(), adw_is_dark()),
                    thread_root,
                );
            }
        }
        None if expanded => list.append(&reply_skeleton_row(depth.saturating_add(1))),
        None => {}
    }
    if threads.replying_to == Some(commit.id.as_str()) {
        list.append(&reply_composer_row(threads.composer, depth));
    }
}

pub fn append_thread(
    list: &gtk::ListBox,
    ancestors: &[Commit],
    commit: &Commit,
    replies: &[Commit],
    threads: &ThreadState<'_>,
    ctx: &FeedCtx,
) {
    let dark = adw_is_dark();
    let mut previous = None;
    let mut previous_author: Option<String> = None;
    for ancestor in ancestors {
        let grouped = same_author(previous_author.as_deref(), ancestor);
        list.append(&commit_row(
            ancestor,
            previous.as_deref(),
            ctx,
            CommitChrome {
                connected: true,
                terminator: false,
                grouped,
                ..CommitChrome::default()
            },
            None,
        ));
        previous = Some(lane_color(ancestor.author.as_ref(), dark));
        previous_author = ancestor.author.as_ref().map(|a| a.id.clone());
    }
    let expanded = threads.expanded.contains(&commit.id);
    let shown = visible_replies(replies, expanded, 0);
    list.append(&commit_row(
        commit,
        previous.as_deref(),
        ctx,
        CommitChrome {
            focused: true,
            last: shown.is_empty(),
            depth: 0,
            connected: true,
            terminator: true,
            dashed_in: false,
            grouped: same_author(previous_author.as_deref(), commit),
            spine: !shown.is_empty(),
            ..CommitChrome::default()
        },
        None,
    ));
    if threads.replying_to == Some(commit.id.as_str()) {
        list.append(&reply_composer_row(threads.composer, 0));
    }
    append_nested(
        list,
        shown,
        threads,
        ctx,
        1,
        &lane_color(commit.author.as_ref(), dark),
        &commit.id,
    );
}

pub fn append_related(list: &gtk::ListBox, commits: &[Commit], ctx: &FeedCtx) {
    if commits.is_empty() {
        return;
    }
    list.append(&section_heading("Related commits"));
    // Unrelated threads: each card ends on its own dot (web #1459), not one rail.
    for commit in commits {
        list.append(&commit_row(
            commit,
            None,
            ctx,
            CommitChrome {
                connected: false,
                terminator: true,
                ..CommitChrome::default()
            },
            None,
        ));
    }
}

pub fn append_series(list: &gtk::ListBox, commits: &[Commit], ctx: &FeedCtx) {
    if commits.is_empty() {
        return;
    }
    list.append(&section_heading("In this series"));
    let dark = adw_is_dark();
    let mut previous = None;
    for commit in commits {
        list.append(&commit_row(
            commit,
            previous.as_deref(),
            ctx,
            CommitChrome {
                connected: true,
                terminator: true,
                ..CommitChrome::default()
            },
            None,
        ));
        previous = Some(lane_color(commit.author.as_ref(), dark));
    }
}

fn section_heading(title: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-related-head");
    let title = gtk::Label::new(Some(title));
    title.add_css_class("dn-related-title");
    title.set_xalign(0.0);
    row.set_child(Some(&title));
    row
}

pub fn replying_to_label(author: &str, selected: &[&str]) -> String {
    let mut parts = Vec::with_capacity(selected.len() + 1);
    parts.push(format!("@{author}"));
    for handle in selected {
        parts.push(format!("@{handle}"));
    }
    match parts.as_slice() {
        [only] => format!("Replying to {only}"),
        [first, second] => format!("Replying to {first} and {second}"),
        [first, rest @ ..] => {
            let (last, mid) = rest.split_last().unwrap();
            format!("Replying to {first}, {}, and {last}", mid.join(", "))
        }
        [] => "Replying to no one".into(),
    }
}

pub fn reply_recipients_window(
    participants: &[devnull_api::ReplyParticipant],
    excluded: &HashSet<String>,
    author: Option<&str>,
    sender: Sender<AppMsg>,
) -> gtk::Window {
    let win = gtk::Window::new();
    win.set_title(Some("Replying to"));
    win.set_default_width(420);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let intro = gtk::Label::new(Some(
        "Choose who to include. The commit author stays selected. Anyone you mention in your reply will also be notified.",
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    outer.append(&intro);
    if let Some(author) = author {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let name = gtk::Label::new(Some(&format!("@{author}")));
        name.set_xalign(0.0);
        name.add_css_class("dn-name");
        col.append(&name);
        let note = gtk::Label::new(Some("Commit author"));
        note.set_xalign(0.0);
        note.add_css_class("dn-muted");
        col.append(&note);
        col.set_hexpand(true);
        row.append(&col);
        let check = gtk::CheckButton::new();
        check.set_active(true);
        check.set_sensitive(false);
        row.append(&check);
        outer.append(&row);
    }
    let chosen = Rc::new(RefCell::new(excluded.clone()));
    for person in participants {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let name = gtk::Label::new(Some(&format!("@{}", person.handle)));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.add_css_class("dn-name");
        row.append(&name);
        let check = gtk::CheckButton::new();
        check.set_active(!excluded.contains(&person.id));
        pointer(&check);
        let id = person.id.clone();
        let selected = chosen.clone();
        check.connect_toggled(move |btn| {
            if btn.is_active() {
                selected.borrow_mut().remove(&id);
            } else {
                selected.borrow_mut().insert(id.clone());
            }
        });
        row.append(&check);
        outer.append(&row);
    }
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let done = gtk::Button::with_label("Done");
    done.add_css_class("suggested-action");
    pointer(&done);
    let win_done = win.clone();
    done.connect_clicked(move |_| {
        sender.emit(AppMsg::SetReplyExcluded(chosen.borrow().clone()));
        win_done.close();
    });
    actions.append(&done);
    outer.append(&actions);
    win.set_child(Some(&outer));
    win
}

fn same_author(previous_id: Option<&str>, commit: &Commit) -> bool {
    previous_id
        .zip(commit.author.as_ref())
        .is_some_and(|(id, author)| id == author.id)
}

fn thread_open(commit: &Commit, threads: &ThreadState<'_>, depth: u8) -> bool {
    threads.nested.get(&commit.id).is_some_and(|children| {
        !visible_replies(children, threads.expanded.contains(&commit.id), depth).is_empty()
    })
}

fn append_nested(
    list: &gtk::ListBox,
    replies: &[Commit],
    threads: &ThreadState<'_>,
    ctx: &FeedCtx,
    depth: u8,
    parent_lane: &str,
    thread_root: &str,
) {
    let dark = adw_is_dark();
    let parent_rgb = rgb(parent_lane);
    let mut previous = Some(parent_lane.to_string());
    for (index, reply) in replies.iter().enumerate() {
        let last = index + 1 == replies.len();
        let spine = threads.expanded.contains(&reply.id) || thread_open(reply, threads, depth);
        list.append(&commit_row(
            reply,
            previous.as_deref(),
            ctx,
            CommitChrome {
                depth,
                focused: false,
                last,
                first: index == 0,
                grouped: false,
                connected: true,
                terminator: false,
                dashed_in: false,
                spine,
                parent_rgb: Some(parent_rgb),
            },
            Some(thread_root),
        ));
        previous = Some(lane_color(reply.author.as_ref(), dark));
        append_open_thread(list, reply, threads, ctx, depth, thread_root);
    }
}

pub fn append_commit_skeletons(list: &gtk::ListBox, count: usize) {
    for index in 0..count {
        list.append(&commit_skeleton_row(index > 0));
    }
}

pub fn append_notification_skeletons(list: &gtk::ListBox, count: usize) {
    for index in 0..count {
        list.append(&notification_skeleton_row(index > 0));
    }
}

pub fn append_inbox_skeletons(list: &gtk::ListBox, count: usize) {
    for _ in 0..count {
        list.append(&inbox_skeleton_row());
    }
}

pub fn append_thread_skeletons(list: &gtk::ListBox) {
    list.append(&thread_bubble_row(192, false));
    list.append(&thread_bubble_row(256, true));
    list.append(&thread_bubble_row(160, true));
    list.append(&thread_bubble_row(224, false));
}

pub fn content_skeleton_row() -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-commit-row");
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 10);
    box_.add_css_class("dn-skeleton");
    box_.set_hexpand(true);
    box_.set_margin_start(16);
    box_.set_margin_end(16);
    box_.set_margin_top(16);
    box_.set_margin_bottom(16);
    box_.append(&skeleton_bars(&[0.7, 1.0, 0.9, 0.55], 10, 8));
    row.set_child(Some(&box_));
    row
}

pub fn fill_suggestion_skeletons(box_: &gtk::Box) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
    for _ in 0..3 {
        box_.append(&suggestion_skeleton_row());
    }
}

fn commit_skeleton_row(has_previous: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-commit-row");
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer.add_css_class("dn-skeleton");
    outer.set_hexpand(true);
    outer.append(&loading_rail(has_previous));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.add_css_class("dn-commit-content");
    content.set_hexpand(true);
    content.append(&skeleton_bars(&[0.4, 0.8, 0.6], 12, 10));
    content.append(&bone(36, 16));
    outer.append(&content);
    row.set_child(Some(&outer));
    row
}

fn notification_skeleton_row(_has_previous: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-commit-row");
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer.add_css_class("dn-skeleton");
    outer.set_hexpand(true);
    let gray = if adw_is_dark() { "#36363a" } else { "#d3d7dd" };
    outer.append(&rail(
        gray,
        None,
        RailKind::Commit {
            incoming: false,
            terminator: true,
            dashed_in: false,
            reply_tail: false,
        },
    ));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.add_css_class("dn-commit-content");
    content.set_hexpand(true);
    content.append(&bone_circle(32));
    content.append(&skeleton_bars(&[0.5, 0.8], 12, 10));
    outer.append(&content);
    row.set_child(Some(&outer));
    row
}

fn reply_skeleton_row(depth: u8) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-commit-row");
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    outer.add_css_class("dn-skeleton");
    outer.set_hexpand(true);
    outer.set_margin_end(16);
    outer.set_margin_top(8);
    outer.set_margin_bottom(8);
    let rail = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    rail.set_size_request(reply_rail_width(depth.min(MAX_THREAD_DEPTH)), 1);
    outer.append(&rail);
    let node = bone_circle(REPLY_AVATAR);
    node.set_halign(gtk::Align::Start);
    node.set_valign(gtk::Align::Start);
    outer.append(&node);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_hexpand(true);
    content.append(&skeleton_bars(&[0.33, 0.75, 0.28], 12, 8));
    outer.append(&content);
    row.set_child(Some(&outer));
    row
}

fn inbox_skeleton_row() -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.add_css_class("dn-inbox-row");
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    box_.add_css_class("dn-skeleton");
    box_.set_hexpand(true);
    let avatar = bone_circle(36);
    avatar.set_halign(gtk::Align::Start);
    box_.append(&avatar);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 8);
    text.set_hexpand(true);
    text.append(&skeleton_bars(&[0.45, 0.7], 12, 8));
    box_.append(&text);
    row.set_child(Some(&box_));
    row
}

fn thread_bubble_row(width: i32, mine: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    box_.add_css_class("dn-skeleton");
    box_.set_hexpand(true);
    box_.set_margin_start(12);
    box_.set_margin_end(12);
    box_.set_margin_top(4);
    box_.set_margin_bottom(4);
    if mine {
        box_.append(&hexpand_spacer());
    }
    let bubble = bone(width, 36);
    bubble.add_css_class("dn-skeleton-bubble");
    box_.append(&bubble);
    if !mine {
        box_.append(&hexpand_spacer());
    }
    row.set_child(Some(&box_));
    row
}

fn suggestion_skeleton_row() -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.add_css_class("dn-suggest-row");
    row.add_css_class("dn-skeleton");
    row.set_overflow(gtk::Overflow::Visible);
    let avatar = bone_circle(36);
    avatar.set_halign(gtk::Align::Start);
    row.append(&avatar);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 6);
    col.set_hexpand(true);
    col.append(&skeleton_bars(&[0.55, 0.4], 12, 6));
    row.append(&col);
    row.append(&bone(32, 32));
    row
}

fn loading_rail(has_previous: bool) -> gtk::DrawingArea {
    let gray = if adw_is_dark() { "#36363a" } else { "#d3d7dd" };
    rail(
        gray,
        has_previous.then_some(gray),
        RailKind::Commit {
            incoming: has_previous,
            terminator: false,
            dashed_in: false,
            reply_tail: false,
        },
    )
}

fn skeleton_bars(fracs: &[f32], height: i32, gap: i32) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.add_css_class("dn-skeleton-bars");
    area.add_css_class("dn-skeleton-pulse");
    area.set_hexpand(true);
    area.set_halign(gtk::Align::Fill);
    let n = fracs.len().max(1) as i32;
    area.set_content_height(n * height + (n - 1) * gap);
    let fracs = fracs.to_vec();
    area.set_draw_func(move |_, cairo, width, _height| {
        let (wr, wg, wb) = wash_rgb(adw_is_dark());
        cairo.set_source_rgb(wr, wg, wb);
        let mut y = 0.0;
        for &frac in &fracs {
            let w = (f64::from(width) * f64::from(frac)).max(24.0);
            rounded_cell(cairo, 0.0, y, w, f64::from(height), 4.0);
            let _ = cairo.fill();
            y += f64::from(height + gap);
        }
    });
    area
}

fn bone(width: i32, height: i32) -> gtk::Box {
    let bone = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    bone.add_css_class("dn-bone");
    bone.add_css_class("dn-skeleton-pulse");
    bone.set_size_request(width, height);
    bone.set_hexpand(false);
    bone.set_halign(gtk::Align::Start);
    bone
}

fn bone_circle(size: i32) -> gtk::Box {
    let bone = bone(size, size);
    bone.add_css_class("dn-bone-circle");
    bone
}

fn hexpand_spacer() -> gtk::Box {
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    spacer
}

fn wash_rgb(dark: bool) -> (f64, f64, f64) {
    if dark {
        (0.14, 0.14, 0.15)
    } else {
        (0.93, 0.94, 0.95)
    }
}

pub fn quote_window(
    commit: &Commit,
    me: Option<&User>,
    orgs: &[User],
    selected: Option<&User>,
    sender: Sender<AppMsg>,
) -> (gtk::Window, gtk::TextView) {
    let win = gtk::Window::new();
    win.set_title(Some(&format!(
        "Quote @{}",
        commit
            .author
            .as_ref()
            .map(|a| a.username.as_str())
            .unwrap_or("commit")
    )));
    win.set_default_width(520);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let intro = gtk::Label::new(Some(
        "Write a commit of your own. The quoted commit is embedded below it.",
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    outer.append(&intro);
    let compose = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    compose.set_valign(gtk::Align::Start);
    if me.is_some() {
        let face = selected.or(me);
        let avatar = gtk::Button::new();
        avatar.add_css_class("flat");
        avatar.add_css_class("dn-composer-avatar");
        avatar.set_tooltip_text(Some(if orgs.is_empty() {
            "Your profile"
        } else {
            "Post as"
        }));
        pointer(&avatar);
        let avatar_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        fill_author_avatar(&avatar_box, face, 36, false);
        avatar.set_child(Some(&avatar_box));
        if !orgs.is_empty() {
            let menu = gtk::Popover::new();
            menu.set_autohide(true);
            menu.set_has_arrow(true);
            menu.set_position(gtk::PositionType::Bottom);
            fill_author_menu(&menu, me, orgs, selected, sender.clone());
            menu.set_parent(&avatar);
            avatar.connect_clicked(move |_| menu.popup());
        }
        compose.append(&avatar);
    }
    let view = gtk::TextView::new();
    view.set_wrap_mode(gtk::WrapMode::WordChar);
    view.add_css_class("dn-composer-text");
    view.set_hexpand(true);
    view.set_height_request(80);
    compose.append(&view);
    outer.append(&compose);
    outer.append(&quoted_commit_widget(Some(commit), sender.clone()));
    let color_hint = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    color_hint.add_css_class("dn-color-hint");
    color_hint.set_height_request(28);
    color_hint.set_opacity(0.0);
    color_hint.set_sensitive(false);
    let color_label = gtk::Label::new(None);
    color_label.add_css_class("dn-muted");
    color_label.set_xalign(0.0);
    color_label.set_hexpand(true);
    color_hint.append(&color_label);
    let use_color = gtk::Button::with_label("Use as color");
    use_color.add_css_class("flat");
    use_color.add_css_class("dn-color-hint-btn");
    use_color.set_sensitive(false);
    pointer(&use_color);
    color_hint.append(&use_color);
    outer.append(&color_hint);
    let sync_hint = {
        let view = view.clone();
        let color_hint = color_hint.clone();
        let color_label = color_label.clone();
        let use_color = use_color.clone();
        move || {
            let buf = view.buffer();
            let body = buf
                .text(&buf.start_iter(), &buf.end_iter(), false)
                .to_string();
            match body::ambiguous_color_in_draft(&body) {
                Some((_, hex)) => {
                    let markup = format!("color({hex})");
                    color_label.set_markup(&format!(
                        "For a swatch, use <tt>{}</tt>.",
                        glib::markup_escape_text(&markup)
                    ));
                    color_hint.set_opacity(1.0);
                    color_hint.set_sensitive(true);
                    use_color.set_sensitive(true);
                }
                None => {
                    color_label.set_markup("For a swatch, use <tt>color(#a1234567)</tt>.");
                    color_hint.set_opacity(0.0);
                    color_hint.set_sensitive(false);
                    use_color.set_sensitive(false);
                }
            }
        }
    };
    sync_hint();
    let sync_on_change = sync_hint.clone();
    view.buffer().connect_changed(move |_| sync_on_change());
    let view_fix = view.clone();
    use_color.connect_clicked(move |_| {
        let buf = view_fix.buffer();
        let body = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        let Some((next, caret)) = body::apply_color_swatch_hint(&body) else {
            return;
        };
        buf.set_text(&next);
        let insert = buf.iter_at_offset(caret as i32);
        buf.place_cursor(&insert);
        view_fix.grab_focus();
    });
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let emoji = gtk::Button::from_icon_name("dn-smile-symbolic");
    emoji.add_css_class("flat");
    emoji.add_css_class("dn-composer-icon");
    emoji.set_tooltip_text(Some("Emoji"));
    pointer(&emoji);
    let emoji_sender = sender.clone();
    emoji.connect_clicked(move |_| emoji_sender.emit(AppMsg::PickEmoji));
    row.append(&emoji);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    row.append(&spacer);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    pointer(&cancel);
    let win_cancel = win.clone();
    cancel.connect_clicked(move |_| win_cancel.close());
    row.append(&cancel);
    let submit = gtk::Button::with_label("Quote");
    submit.add_css_class("suggested-action");
    pointer(&submit);
    let id = commit.id.clone();
    let win_submit = win.clone();
    let view_submit = view.clone();
    submit.connect_clicked(move |_| {
        let buf = view_submit.buffer();
        let body = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        sender.emit(AppMsg::SubmitQuote(id.clone(), body));
        win_submit.close();
    });
    row.append(&submit);
    outer.append(&row);
    win.set_child(Some(&outer));
    (win, view)
}

const REPORT_REASONS: &[(&str, &str)] = &[
    ("spam", "Spam or misleading links"),
    ("harassment", "Harassment or hate"),
    ("unsafe", "Harmful or private information"),
    ("other", "Something else"),
];

pub fn guild_members_window(
    handle: &str,
    members: &[User],
    has_more: bool,
    sender: Sender<AppMsg>,
) -> (gtk::Window, gtk::ListBox) {
    let win = gtk::Window::new();
    win.set_title(Some(&format!("#{handle} members")));
    win.set_default_width(420);
    win.set_default_height(520);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    let list = gtk::ListBox::new();
    list.add_css_class("dn-feed");
    list.set_selection_mode(gtk::SelectionMode::None);
    if members.is_empty() {
        list.append(&empty_row(
            "No members yet",
            "Join this guild to show up here.",
        ));
    } else {
        append_guild_members(&list, members, has_more, sender);
    }
    scroll.set_child(Some(&list));
    outer.append(&scroll);
    win.set_child(Some(&outer));
    win.connect_map(apply_pointer_cursors);
    (win, list)
}

pub fn append_guild_members(
    list: &gtk::ListBox,
    members: &[User],
    has_more: bool,
    sender: Sender<AppMsg>,
) {
    // Drop a previous Load more row before appending the next page.
    if let Some(last) = list.last_child() {
        if last.has_css_class("dn-guild-members-more") {
            list.remove(&last);
        }
    }
    for user in members {
        list.append(&search_user_row(user, sender.clone()));
    }
    if has_more {
        let more = gtk::Button::with_label("Load more");
        more.add_css_class("flat");
        more.add_css_class("dn-text-btn");
        pointer(&more);
        more.connect_clicked(move |_| sender.emit(AppMsg::LoadMoreGuildMembers));
        let row = gtk::ListBoxRow::new();
        row.add_css_class("dn-guild-members-more");
        row.set_selectable(false);
        row.set_activatable(false);
        row.set_child(Some(&more));
        list.append(&row);
    }
}

pub fn create_guild_window(sender: Sender<AppMsg>) -> gtk::Window {
    guild_form_window(
        "Create guild",
        None,
        move |name, description, emoji, handle, _remove_icon| {
            sender.emit(AppMsg::SubmitCreateGuild {
                name,
                description,
                emoji,
                handle,
            });
        },
    )
}

pub fn edit_guild_window(guild: &Guild, sender: Sender<AppMsg>) -> gtk::Window {
    let handle = guild.handle.clone();
    guild_form_window(
        "Edit guild",
        Some(guild),
        move |name, description, emoji, _handle, remove_icon| {
            sender.emit(AppMsg::SubmitEditGuild {
                handle: handle.clone(),
                name,
                description,
                emoji,
                remove_icon,
            });
        },
    )
}

fn guild_form_window(
    title: &str,
    guild: Option<&Guild>,
    on_submit: impl Fn(String, String, String, Option<String>, bool) + 'static,
) -> gtk::Window {
    let win = gtk::Window::new();
    win.set_title(Some(title));
    win.set_default_width(480);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let name = gtk::Entry::new();
    name.set_placeholder_text(Some("Display name"));
    if let Some(guild) = guild {
        name.set_text(&guild.name);
    }
    outer.append(&labeled_field("Name", &name));
    let handle = gtk::Entry::new();
    handle.set_placeholder_text(Some("Handle (optional, from the name)"));
    if let Some(guild) = guild {
        handle.set_text(&guild.handle);
        handle.set_sensitive(false);
    }
    outer.append(&labeled_field("Handle", &handle));
    let emoji = gtk::Entry::new();
    emoji.set_placeholder_text(Some("Emoji, e.g. 🦀"));
    emoji.set_text(
        guild
            .and_then(|guild| guild.emoji.as_deref())
            .unwrap_or("🦀"),
    );
    outer.append(&labeled_field("Emoji", &emoji));
    let description = gtk::TextView::new();
    description.set_wrap_mode(gtk::WrapMode::WordChar);
    description.add_css_class("dn-composer-text");
    description.set_hexpand(true);
    description.set_height_request(96);
    if let Some(text) = guild.and_then(|guild| guild.description.as_deref()) {
        description.buffer().set_text(text);
    }
    let desc_label = gtk::Label::new(Some("Description"));
    desc_label.set_xalign(0.0);
    outer.append(&desc_label);
    outer.append(&description);
    let remove_icon = gtk::CheckButton::with_label("Remove current icon");
    remove_icon.set_visible(guild.is_some_and(|guild| guild.icon_url.is_some()));
    outer.append(&remove_icon);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    pointer(&cancel);
    let win_cancel = win.clone();
    cancel.connect_clicked(move |_| win_cancel.close());
    row.append(&cancel);
    let submit = gtk::Button::with_label(if guild.is_some() { "Save" } else { "Create" });
    submit.add_css_class("suggested-action");
    pointer(&submit);
    let win_submit = win.clone();
    let editing = guild.is_some();
    submit.connect_clicked(move |_| {
        let name = name.text().trim().to_string();
        let emoji = emoji.text().trim().to_string();
        let handle_text = handle.text().trim().to_string();
        let buf = description.buffer();
        let description = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .trim()
            .to_string();
        if name.is_empty() || emoji.is_empty() || description.is_empty() {
            return;
        }
        let handle = if editing || handle_text.is_empty() {
            None
        } else {
            Some(handle_text)
        };
        on_submit(name, description, emoji, handle, remove_icon.is_active());
        win_submit.close();
    });
    row.append(&submit);
    outer.append(&row);
    win.set_child(Some(&outer));
    win.connect_map(apply_pointer_cursors);
    win
}

fn labeled_field(label: &str, child: &impl IsA<gtk::Widget>) -> gtk::Box {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let caption = gtk::Label::new(Some(label));
    caption.set_xalign(0.0);
    col.append(&caption);
    col.append(child);
    col
}

pub fn guild_post_window(handle: &str, sender: Sender<AppMsg>) -> gtk::Window {
    let win = gtk::Window::new();
    win.set_title(Some(&format!("Post to #{handle}")));
    win.set_default_width(480);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let intro = gtk::Label::new(Some(
        "Board posts stay on this guild. They are not shown in general logs.",
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    outer.append(&intro);
    let view = gtk::TextView::new();
    view.set_wrap_mode(gtk::WrapMode::WordChar);
    view.add_css_class("dn-composer-text");
    view.set_hexpand(true);
    view.set_height_request(120);
    outer.append(&view);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    pointer(&cancel);
    let win_cancel = win.clone();
    cancel.connect_clicked(move |_| win_cancel.close());
    row.append(&cancel);
    let submit = gtk::Button::with_label("Commit");
    submit.add_css_class("suggested-action");
    pointer(&submit);
    let handle = handle.to_owned();
    let win_submit = win.clone();
    submit.connect_clicked(move |_| {
        let buf = view.buffer();
        let body = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        sender.emit(AppMsg::SubmitGuildPost {
            handle: handle.clone(),
            body,
        });
        win_submit.close();
    });
    row.append(&submit);
    outer.append(&row);
    win.set_child(Some(&outer));
    win.connect_map(apply_pointer_cursors);
    win
}

pub fn report_guild_window(handle: &str, name: &str, sender: Sender<AppMsg>) -> gtk::Window {
    let win = gtk::Window::new();
    win.set_title(Some("Report guild"));
    win.set_default_width(480);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let intro = gtk::Label::new(Some(&format!(
        "Report #{handle} ({name}). Your report is private and goes to moderators."
    )));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    outer.append(&intro);
    let details_label = gtk::Label::new(Some("Details"));
    details_label.set_xalign(0.0);
    outer.append(&details_label);
    let details = gtk::TextView::new();
    details.set_wrap_mode(gtk::WrapMode::WordChar);
    details.add_css_class("dn-composer-text");
    details.set_hexpand(true);
    details.set_height_request(96);
    outer.append(&details);
    let hint = gtk::Label::new(Some("Add context for moderators. Up to 500 characters."));
    hint.add_css_class("dn-muted");
    hint.set_xalign(0.0);
    outer.append(&hint);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    pointer(&cancel);
    let win_cancel = win.clone();
    cancel.connect_clicked(move |_| win_cancel.close());
    row.append(&cancel);
    let submit = gtk::Button::with_label("Report");
    submit.add_css_class("destructive-action");
    pointer(&submit);
    let handle = handle.to_owned();
    let win_submit = win.clone();
    submit.connect_clicked(move |_| {
        let buf = details.buffer();
        let mut details = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        if details.trim().is_empty() {
            return;
        }
        // API FormRequest: details required, max 500 (#1622).
        if details.chars().count() > 500 {
            details = details.chars().take(500).collect();
        }
        sender.emit(AppMsg::SubmitGuildReport {
            handle: handle.clone(),
            details,
        });
        win_submit.close();
    });
    row.append(&submit);
    outer.append(&row);
    win.set_child(Some(&outer));
    win.connect_map(apply_pointer_cursors);
    win
}

pub fn report_window(commit: &Commit, sender: Sender<AppMsg>) -> gtk::Window {
    let win = gtk::Window::new();
    win.set_title(Some("Report commit"));
    win.set_default_width(480);
    win.set_modal(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let intro = gtk::Label::new(Some(
        "Your report is private. Attachments are visible only to you and moderators. Reporting does not hide this commit.",
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    outer.append(&intro);
    if let Some(body) = commit.body.as_deref().filter(|body| !body.is_empty()) {
        let excerpt = gtk::Label::new(Some(body));
        excerpt.set_wrap(true);
        excerpt.set_xalign(0.0);
        excerpt.set_max_width_chars(60);
        excerpt.set_lines(3);
        excerpt.set_ellipsize(pango::EllipsizeMode::End);
        excerpt.add_css_class("dn-report-excerpt");
        outer.append(&excerpt);
    }
    let legend = gtk::Label::new(Some("Why are you reporting this commit?"));
    legend.set_xalign(0.0);
    legend.add_css_class("dn-name");
    outer.append(&legend);
    let reason = Rc::new(RefCell::new(String::new()));
    let mut group: Option<gtk::CheckButton> = None;
    for (value, label) in REPORT_REASONS {
        let radio = gtk::CheckButton::with_label(label);
        radio.add_css_class("dn-report-reason");
        pointer(&radio);
        if let Some(leader) = &group {
            radio.set_group(Some(leader));
        } else {
            group = Some(radio.clone());
        }
        let chosen = reason.clone();
        let key = (*value).to_owned();
        radio.connect_toggled(move |btn| {
            if btn.is_active() {
                *chosen.borrow_mut() = key.clone();
            }
        });
        outer.append(&radio);
    }
    let details_label = gtk::Label::new(Some("Details (optional)"));
    details_label.set_xalign(0.0);
    outer.append(&details_label);
    let details = gtk::TextView::new();
    details.set_wrap_mode(gtk::WrapMode::WordChar);
    details.add_css_class("dn-composer-text");
    details.set_hexpand(true);
    details.set_height_request(72);
    outer.append(&details);
    let hint = gtk::Label::new(Some("Add context for moderators. Up to 500 characters."));
    hint.add_css_class("dn-muted");
    hint.set_xalign(0.0);
    outer.append(&hint);
    let images = Rc::new(RefCell::new(Vec::<Upload>::new()));
    let previews = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    previews.add_css_class("dn-attach-previews");
    previews.set_visible(false);
    let attach_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let attach = gtk::Button::new();
    attach.set_icon_name("dn-image-plus-symbolic");
    attach.add_css_class("flat");
    attach.add_css_class("dn-composer-icon");
    attach.set_tooltip_text(Some("Attach up to 3 images"));
    pointer(&attach);
    let images_pick = images.clone();
    let previews_pick = previews.clone();
    let attach_btn = attach.clone();
    let win_pick = win.clone();
    attach.connect_clicked(move |_| {
        let dialog = gtk::FileDialog::new();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Images"));
        filter.add_mime_type("image/jpeg");
        filter.add_mime_type("image/png");
        filter.add_mime_type("image/webp");
        let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        dialog.set_default_filter(Some(&filter));
        let images = images_pick.clone();
        let previews = previews_pick.clone();
        let attach = attach_btn.clone();
        dialog.open_multiple(
            Some(&win_pick),
            None::<&gtk::gio::Cancellable>,
            move |result| {
                let Ok(files) = result else {
                    return;
                };
                let mut batch = Vec::new();
                for i in 0..files.n_items() {
                    if let Some(file) = files
                        .item(i)
                        .and_then(|o| o.downcast::<gtk::gio::File>().ok())
                    {
                        if let Some(upload) = read_upload_file(&file) {
                            batch.push(upload);
                        }
                    }
                }
                if batch.is_empty() {
                    return;
                }
                let mut store = images.borrow_mut();
                let room = 3usize.saturating_sub(store.len());
                store.extend(batch.into_iter().take(room));
                refresh_report_previews(&previews, &store, images.clone(), &attach);
                attach.set_sensitive(store.len() < 3);
                previews.set_visible(!store.is_empty());
            },
        );
    });
    attach_row.append(&attach);
    let attach_hint = gtk::Label::new(Some("Optional evidence for moderators."));
    attach_hint.add_css_class("dn-muted");
    attach_hint.set_xalign(0.0);
    attach_hint.set_hexpand(true);
    attach_row.append(&attach_hint);
    outer.append(&attach_row);
    outer.append(&previews);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    pointer(&cancel);
    let win_cancel = win.clone();
    cancel.connect_clicked(move |_| win_cancel.close());
    row.append(&cancel);
    let submit = gtk::Button::with_label("Send report");
    submit.add_css_class("suggested-action");
    pointer(&submit);
    let id = commit.id.clone();
    let win_submit = win.clone();
    let chosen = reason.clone();
    let images_submit = images.clone();
    submit.connect_clicked(move |_| {
        let reason = chosen.borrow().clone();
        if reason.is_empty() {
            return;
        }
        let buf = details.buffer();
        let details = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        let images = std::mem::take(&mut *images_submit.borrow_mut());
        sender.emit(AppMsg::SubmitReport {
            id: id.clone(),
            reason,
            details,
            images,
        });
        win_submit.close();
    });
    row.append(&submit);
    outer.append(&row);
    win.set_child(Some(&outer));
    win
}

fn refresh_report_previews(
    previews: &gtk::Box,
    uploads: &[Upload],
    store: Rc<RefCell<Vec<Upload>>>,
    attach: &gtk::Button,
) {
    while let Some(child) = previews.first_child() {
        previews.remove(&child);
    }
    for (index, upload) in uploads.iter().enumerate() {
        let wrap = gtk::Overlay::new();
        wrap.add_css_class("dn-attach-thumb");
        wrap.set_overflow(gtk::Overflow::Hidden);
        wrap.set_size_request(80, 80);
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_size_request(80, 80);
        images::bind_bytes(&pic, &upload.data);
        wrap.set_child(Some(&pic));
        let remove = gtk::Button::from_icon_name("dn-x-symbolic");
        remove.add_css_class("flat");
        remove.add_css_class("circular");
        remove.add_css_class("dn-attach-remove");
        remove.set_halign(gtk::Align::End);
        remove.set_valign(gtk::Align::Start);
        pointer(&remove);
        let store = store.clone();
        let host = previews.clone();
        let attach = attach.clone();
        remove.connect_clicked(move |_| {
            {
                let mut images = store.borrow_mut();
                if index < images.len() {
                    images.remove(index);
                }
            }
            refresh_report_previews(&host, &store.borrow(), store.clone(), &attach);
            attach.set_sensitive(store.borrow().len() < 3);
            host.set_visible(!store.borrow().is_empty());
        });
        wrap.add_overlay(&remove);
        previews.append(&wrap);
    }
}

pub fn compose_dialog() -> (adw::Dialog, gtk::Box) {
    let dialog = adw::Dialog::new();
    dialog.set_title("Write a commit");
    dialog.set_content_width(576);
    dialog.set_follows_content_size(true);
    dialog.add_css_class("dn-compose-dialog");

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    let host = gtk::Box::new(gtk::Orientation::Vertical, 0);
    host.set_hexpand(true);
    toolbar.set_content(Some(&host));
    dialog.set_child(Some(&toolbar));
    (dialog, host)
}

pub fn shortcuts_dialog(has_remotes: bool) -> adw::Dialog {
    let dialog = adw::Dialog::new();
    dialog.set_title("Keyboard shortcuts");
    dialog.set_content_width(780);
    dialog.set_content_height(520);
    dialog.set_follows_content_size(false);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 16);
    outer.add_css_class("dn-shortcuts");
    outer.set_margin_top(8);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);
    let intro = gtk::Label::new(Some(
        "They work anywhere except while you're typing. Commit and preview work in the composer.",
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    outer.append(&intro);
    let columns = gtk::Box::new(gtk::Orientation::Horizontal, 32);
    columns.set_homogeneous(true);
    columns.add_css_class("dn-shortcuts-grid");
    let go_to = go_to_shortcuts(has_remotes);
    let commits = gtk::Box::new(gtk::Orientation::Vertical, 24);
    commits.append(&shortcut_group("Commits", SHORTCUT_COMMITS));
    let go = gtk::Box::new(gtk::Orientation::Vertical, 24);
    go.append(&shortcut_group("Go to", &go_to));
    let write = gtk::Box::new(gtk::Orientation::Vertical, 24);
    write.append(&shortcut_group("Write", SHORTCUT_WRITE));
    write.append(&shortcut_group("Anywhere", SHORTCUT_ANYWHERE));
    columns.append(&commits);
    columns.append(&go);
    columns.append(&write);
    outer.append(&columns);
    scroll.set_child(Some(&outer));
    toolbar.set_content(Some(&scroll));
    dialog.set_child(Some(&toolbar));
    dialog.connect_map(apply_pointer_cursors);
    dialog
}

type ShortcutChord = &'static [&'static str];
type ShortcutRow = (ShortcutChord, &'static str);

const SHORTCUT_COMMITS: &[ShortcutRow] = &[
    (&["j"], "Next"),
    (&["k"], "Previous"),
    (&["↵"], "Open"),
    (&["r"], "Reply"),
    (&["q"], "Quote"),
    (&["s"], "Star or unstar"),
    (&["o"], "Show or hide replies"),
    (&["y"], "Copy link"),
];

const SHORTCUT_GO_TO: &[ShortcutRow] = &[
    (&["g", "l"], "Your log"),
    (&["g", "f"], "Following"),
    (&["g", "a"], "Latest"),
    (&["g", "e"], "Trending"),
    (&["g", "p"], "Your profile"),
    (&["g", "n"], "Notifications"),
    (&["g", "*"], "Starred"),
    (&["g", "s"], "Settings"),
];

const SHORTCUT_WRITE: &[ShortcutRow] = &[
    (&["c"], "New commit"),
    (&["Ctrl", "↵"], "Commit"),
    (&["Ctrl", "Shift", "P"], "Preview"),
];

const SHORTCUT_ANYWHERE: &[ShortcutRow] = &[(&["?"], "Show this list")];

fn go_to_shortcuts(has_remotes: bool) -> Vec<ShortcutRow> {
    let mut rows = SHORTCUT_GO_TO.to_vec();
    if has_remotes {
        rows.insert(6, (&["g", "m"], "Remotes"));
    }
    rows
}

fn shortcut_group(title: &str, shortcuts: &[ShortcutRow]) -> gtk::Box {
    let group = gtk::Box::new(gtk::Orientation::Vertical, 0);
    group.add_css_class("dn-shortcut-group");
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("dn-shortcut-heading");
    heading.set_xalign(0.0);
    group.append(&heading);
    if title == "Anywhere" {
        group.append(&shortcut_row_chords(&[&["Ctrl", "K"], &["/"]], "Search"));
    }
    for (keys, label) in shortcuts {
        group.append(&shortcut_row(keys, label));
    }
    group
}

fn shortcut_row(keys: &[&str], label: &str) -> gtk::Widget {
    shortcut_row_chords(&[keys], label)
}

fn shortcut_row_chords(chords: &[&[&str]], label: &str) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.add_css_class("dn-shortcut");
    let text = gtk::Label::new(Some(label));
    text.set_xalign(0.0);
    text.set_hexpand(true);
    row.append(&text);
    let keys_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    keys_box.set_valign(gtk::Align::Center);
    for (index, keys) in chords.iter().enumerate() {
        if index > 0 {
            let or = gtk::Label::new(Some("or"));
            or.add_css_class("dn-muted");
            or.add_css_class("dn-mono");
            keys_box.append(&or);
        }
        for key in *keys {
            let kbd = gtk::Label::new(Some(key));
            kbd.add_css_class("dn-kbd");
            kbd.set_valign(gtk::Align::Center);
            keys_box.append(&kbd);
        }
    }
    row.append(&keys_box);
    row.upcast()
}

pub fn go_live_dialog(sender: Sender<AppMsg>) -> adw::Dialog {
    let dialog = adw::Dialog::new();
    dialog.set_title("Go live");
    dialog.set_content_width(420);
    dialog.set_follows_content_size(true);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.add_css_class("dn-go-live");
    body.set_margin_top(8);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);

    let intro = gtk::Label::new(Some(
        "Share your YouTube or Twitch stream and your avatar gets a live marker that sends people to it, for as long as you choose.",
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    intro.add_css_class("dn-muted");
    body.append(&intro);

    let url_label = gtk::Label::new(Some("Stream link"));
    url_label.set_xalign(0.0);
    url_label.add_css_class("dn-muted");
    body.append(&url_label);
    let url = gtk::Entry::new();
    url.set_placeholder_text(Some("YouTube or Twitch URL"));
    url.set_hexpand(true);
    body.append(&url);

    let hours_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let for_label = gtk::Label::new(Some("For"));
    for_label.add_css_class("dn-muted");
    hours_row.append(&for_label);
    let hours_value = gtk::Label::new(Some("2 hours"));
    hours_value.set_hexpand(true);
    hours_value.set_xalign(0.0);
    hours_row.append(&hours_value);
    body.append(&hours_row);

    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 1.0, 12.0, 1.0);
    scale.set_digits(0);
    scale.set_draw_value(false);
    scale.set_value(2.0);
    scale.set_hexpand(true);
    let hours_value_scale = hours_value.clone();
    scale.connect_value_changed(move |scale| {
        let hours = scale.value().round() as i64;
        let label = if hours == 1 {
            "1 hour".to_owned()
        } else {
            format!("{hours} hours")
        };
        hours_value_scale.set_label(&label);
    });
    body.append(&scale);
    let range = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let one = gtk::Label::new(Some("1h"));
    one.add_css_class("dn-muted");
    one.add_css_class("dn-mono");
    one.set_hexpand(true);
    one.set_xalign(0.0);
    range.append(&one);
    let twelve = gtk::Label::new(Some("12h"));
    twelve.add_css_class("dn-muted");
    twelve.add_css_class("dn-mono");
    twelve.set_xalign(1.0);
    range.append(&twelve);
    body.append(&range);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    pointer(&cancel);
    let dialog_cancel = dialog.clone();
    cancel.connect_clicked(move |_| {
        dialog_cancel.close();
    });
    actions.append(&cancel);
    let go = gtk::Button::with_label("Go live");
    go.add_css_class("suggested-action");
    pointer(&go);
    let dialog_go = dialog.clone();
    go.connect_clicked(move |_| {
        sender.emit(AppMsg::GoLiveSubmit {
            url: url.text().to_string(),
            hours: scale.value().round() as i64,
        });
        dialog_go.close();
    });
    actions.append(&go);
    body.append(&actions);

    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));
    dialog.connect_map(apply_pointer_cursors);
    dialog
}

pub struct SearchOmnibox {
    pub window: gtk::Window,
    pub entry: gtk::Entry,
    pub status: gtk::Label,
    pub list: gtk::ListBox,
    topics: RefCell<Vec<HotTopic>>,
    sender: Sender<AppMsg>,
}

impl SearchOmnibox {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        let window = gtk::Window::new();
        window.set_title(Some("Search"));
        window.set_modal(true);
        window.set_default_width(576);
        window.set_hide_on_close(true);
        window.add_css_class("dn-omnibox");

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("dn-omnibox-header");
        header.append(&named_icon("dn-search-symbolic", 20));
        let entry = gtk::Entry::new();
        entry.set_placeholder_text(Some("Search developers or commits"));
        entry.set_hexpand(true);
        entry.set_max_length(100);
        entry.add_css_class("dn-omnibox-entry");
        header.append(&entry);
        let esc = gtk::Label::new(Some("esc"));
        esc.add_css_class("dn-kbd");
        esc.set_valign(gtk::Align::Center);
        header.append(&esc);
        root.append(&header);

        let status = gtk::Label::new(None);
        status.add_css_class("dn-omnibox-status");
        status.add_css_class("dn-mono");
        status.add_css_class("dn-muted");
        status.set_xalign(0.0);
        status.set_visible(false);
        root.append(&status);

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_min_content_height(80);
        scroll.set_max_content_height(420);
        scroll.set_propagate_natural_height(true);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        list.add_css_class("dn-omnibox-list");
        scroll.set_child(Some(&list));
        root.append(&scroll);

        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        footer.add_css_class("dn-omnibox-footer");
        footer.append(&hint("↑↓", "to move"));
        footer.append(&hint("↵", "to open"));
        footer.append(&hint("@", "for developers"));
        let anywhere = hint("Ctrl+K", "anywhere");
        anywhere.set_hexpand(true);
        anywhere.set_halign(gtk::Align::End);
        footer.append(&anywhere);
        root.append(&footer);

        window.set_child(Some(&root));

        let keys = gtk::EventControllerKey::new();
        let win_keys = window.clone();
        let list_keys = list.clone();
        let entry_keys = entry.clone();
        let sender_keys = sender.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                win_keys.set_visible(false);
                return gtk::glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::Down {
                move_omnibox_selection(&list_keys, 1);
                return gtk::glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::Up {
                move_omnibox_selection(&list_keys, -1);
                return gtk::glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::Return || key == gtk::gdk::Key::KP_Enter {
                if let Some(row) = list_keys.selected_row() {
                    row.activate();
                    return gtk::glib::Propagation::Stop;
                }
                let q = entry_keys.text().trim().to_string();
                if !q.is_empty() && q != "@" {
                    win_keys.set_visible(false);
                    sender_keys.emit(AppMsg::RunSearch(q));
                    return gtk::glib::Propagation::Stop;
                }
            }
            gtk::glib::Propagation::Proceed
        });
        entry.add_controller(keys);

        entry.connect_changed({
            let sender = sender.clone();
            move |entry| sender.emit(AppMsg::OmniboxQuery(entry.text().to_string()))
        });

        Self {
            window,
            entry,
            status,
            list,
            topics: RefCell::new(Vec::new()),
            sender,
        }
    }

    pub fn set_topics(&self, topics: &[HotTopic]) {
        *self.topics.borrow_mut() = topics.iter().take(5).cloned().collect();
    }

    pub fn open(&self, recent: &[String]) {
        if adw_is_dark() {
            self.window.add_css_class("dark");
        } else {
            self.window.remove_css_class("dark");
        }
        self.entry.set_text("");
        self.set_status(None);
        self.show_suggestions(recent);
        if self.list.row_at_index(0).is_none() {
            self.set_status(Some("Start typing to search"));
        }
        self.window.present();
        self.entry.grab_focus();
    }

    pub fn close(&self) {
        self.window.set_visible(false);
    }

    pub fn set_status(&self, text: Option<&str>) {
        match text {
            Some(text) => {
                self.status.set_label(text);
                self.status.set_visible(true);
            }
            None => self.status.set_visible(false),
        }
    }

    pub fn show_skeletons(&self) {
        self.set_status(None);
        clear_list(&self.list);
        for _ in 0..3 {
            self.list.append(&omnibox_skeleton_row());
        }
    }

    pub fn show_suggestions(&self, recent: &[String]) {
        clear_list(&self.list);
        let topics = self.topics.borrow().clone();
        if recent.is_empty() && topics.is_empty() {
            return;
        }
        if !recent.is_empty() {
            self.list
                .append(&omnibox_heading_row(Some("dn-search-symbolic"), "Recent"));
            for term in recent {
                let row = gtk::ListBoxRow::new();
                row.set_activatable(true);
                let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                inner.add_css_class("dn-omnibox-row");
                let label = gtk::Label::new(Some(term));
                label.set_xalign(0.0);
                label.set_hexpand(true);
                label.set_ellipsize(pango::EllipsizeMode::End);
                inner.append(&label);
                inner.append(&named_icon("dn-arrow-right-symbolic", 16));
                row.set_child(Some(&inner));
                let sender = self.sender.clone();
                let window = self.window.clone();
                let picked = term.clone();
                row.connect_activate(move |_| {
                    window.set_visible(false);
                    sender.emit(AppMsg::RunSearch(picked.clone()));
                });
                self.list.append(&row);
            }
            let clear = gtk::ListBoxRow::new();
            clear.set_activatable(true);
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            inner.add_css_class("dn-omnibox-row");
            let label = gtk::Label::new(Some("Clear recent searches"));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.add_css_class("dn-muted");
            inner.append(&label);
            clear.set_child(Some(&inner));
            let sender = self.sender.clone();
            clear.connect_activate(move |_| sender.emit(AppMsg::ClearRecentSearches));
            self.list.append(&clear);
        }
        if !topics.is_empty() {
            self.list.append(&omnibox_heading_row(
                Some("dn-flame-symbolic"),
                "Hot topics",
            ));
            for topic in topics {
                let row = gtk::ListBoxRow::new();
                row.set_activatable(true);
                let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                inner.add_css_class("dn-omnibox-row");
                let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
                col.set_hexpand(true);
                let label = gtk::Label::new(Some(&topic.name));
                label.set_xalign(0.0);
                label.set_hexpand(true);
                label.set_ellipsize(pango::EllipsizeMode::End);
                col.append(&label);
                if let Some(summary) = topic
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    let brief = gtk::Label::new(Some(summary));
                    brief.add_css_class("dn-muted");
                    brief.set_xalign(0.0);
                    brief.set_ellipsize(pango::EllipsizeMode::End);
                    col.append(&brief);
                }
                inner.append(&col);
                inner.append(&named_icon("dn-arrow-right-symbolic", 16));
                row.set_child(Some(&inner));
                let sender = self.sender.clone();
                let window = self.window.clone();
                let id = topic.id.clone();
                row.connect_activate(move |_| {
                    window.set_visible(false);
                    sender.emit(AppMsg::OpenHeadline(id.clone()));
                });
                self.list.append(&row);
            }
        }
        select_first_activatable(&self.list);
    }

    pub fn show_results(&self, term: &str, mut results: SearchResults) {
        let intent = search_intent(term);
        if intent == Intent::Developer {
            results.commits.clear();
        } else {
            results.commits.truncate(5);
        }
        let developers: Vec<User> = if intent == Intent::Topic {
            results.users.into_iter().take(2).collect()
        } else {
            results.users
        };
        let see_all = intent != Intent::Developer;
        if developers.is_empty()
            && results.organizations.is_empty()
            && results.commits.is_empty()
            && !see_all
        {
            self.set_status(Some(&format!("fatal: nothing matches '{term}'")));
            self.show_suggestions(&[]);
            return;
        }
        self.set_status(None);
        clear_list(&self.list);
        if intent == Intent::Topic {
            self.append_commits(&results.commits);
            if see_all {
                self.append_see_all(term);
            }
            self.append_developers(&developers);
            self.append_organizations(&results.organizations);
        } else {
            self.append_developers(&developers);
            self.append_organizations(&results.organizations);
            self.append_commits(&results.commits);
            if see_all {
                self.append_see_all(term);
            }
        }
        select_first_activatable(&self.list);
    }

    fn append_developers(&self, users: &[User]) {
        if users.is_empty() {
            return;
        }
        self.list.append(&omnibox_heading_row(None, "Developers"));
        for user in users {
            let row = gtk::ListBoxRow::new();
            row.set_activatable(true);
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            inner.add_css_class("dn-omnibox-row");
            inner.append(&avatar_widget(Some(user), 36, false));
            let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let names = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let name = gtk::Label::new(Some(user.display_name()));
            name.add_css_class("dn-name");
            name.set_ellipsize(pango::EllipsizeMode::End);
            names.append(&name);
            names.append(&handle_dot(Some(user)));
            let handle = gtk::Label::new(Some(&format!("@{}", user.username)));
            handle.add_css_class("dn-handle");
            names.append(&handle);
            col.append(&names);
            if let Some(bio) = user.bio.as_deref().filter(|s| !s.is_empty()) {
                let bio_l = gtk::Label::new(Some(bio));
                bio_l.add_css_class("dn-muted");
                bio_l.set_xalign(0.0);
                bio_l.set_ellipsize(pango::EllipsizeMode::End);
                col.append(&bio_l);
            }
            inner.append(&col);
            row.set_child(Some(&inner));
            let username = user.username.clone();
            let sender = self.sender.clone();
            let window = self.window.clone();
            row.connect_activate(move |_| {
                window.set_visible(false);
                sender.emit(AppMsg::OpenProfile(username.clone()));
            });
            self.list.append(&row);
        }
    }

    fn append_organizations(&self, organizations: &[Organization]) {
        if organizations.is_empty() {
            return;
        }
        self.list
            .append(&omnibox_heading_row(None, "Organizations"));
        for organization in organizations {
            let row = gtk::ListBoxRow::new();
            row.set_activatable(true);
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            inner.add_css_class("dn-omnibox-row");
            inner.append(&org_avatar_widget(organization, 36, false));
            let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let names = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let name = gtk::Label::new(Some(organization.display_name()));
            name.add_css_class("dn-name");
            name.set_ellipsize(pango::EllipsizeMode::End);
            names.append(&name);
            names.append(&org_handle_dot(organization));
            let handle = gtk::Label::new(Some(&format!("@{}", organization.handle)));
            handle.add_css_class("dn-handle");
            names.append(&handle);
            col.append(&names);
            inner.append(&col);
            row.set_child(Some(&inner));
            let handle = organization.handle.clone();
            let sender = self.sender.clone();
            let window = self.window.clone();
            row.connect_activate(move |_| {
                window.set_visible(false);
                sender.emit(AppMsg::OpenOrganization(handle.clone()));
            });
            self.list.append(&row);
        }
    }

    fn append_commits(&self, commits: &[Commit]) {
        if commits.is_empty() {
            return;
        }
        self.list
            .append(&omnibox_heading_row(None, "Most relevant commits"));
        for commit in commits {
            let row = gtk::ListBoxRow::new();
            row.set_activatable(true);
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            inner.add_css_class("dn-omnibox-row");
            inner.append(&author_avatar_widget(commit.author.as_ref(), 36, false));
            let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let meta = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            if let Some(author) = &commit.author {
                meta.append(&handle_dot(Some(author)));
                let handle = gtk::Label::new(Some(&format!("@{}", author.username)));
                handle.add_css_class("dn-handle");
                meta.append(&handle);
            }
            let time = gtk::Label::new(Some(&relative_time(commit.created_at)));
            time.add_css_class("dn-mono");
            time.add_css_class("dn-muted");
            meta.append(&time);
            col.append(&meta);
            if let Some(body) = commit.body.as_deref().filter(|s| !s.is_empty()) {
                let body_l = gtk::Label::new(Some(body));
                body_l.set_xalign(0.0);
                body_l.set_wrap(true);
                body_l.set_lines(2);
                body_l.set_ellipsize(pango::EllipsizeMode::End);
                col.append(&body_l);
            }
            inner.append(&col);
            row.set_child(Some(&inner));
            let id = commit.id.clone();
            let sender = self.sender.clone();
            let window = self.window.clone();
            row.connect_activate(move |_| {
                window.set_visible(false);
                sender.emit(AppMsg::OpenCommit(id.clone()));
            });
            self.list.append(&row);
        }
    }

    fn append_see_all(&self, term: &str) {
        let row = gtk::ListBoxRow::new();
        row.set_activatable(true);
        let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        inner.add_css_class("dn-omnibox-row");
        let label = gtk::Label::new(Some("See all matching commits"));
        label.add_css_class("dn-omnibox-all");
        label.set_xalign(0.0);
        label.set_hexpand(true);
        inner.append(&label);
        inner.append(&named_icon("dn-arrow-right-symbolic", 16));
        row.set_child(Some(&inner));
        let q = term.to_string();
        let sender = self.sender.clone();
        let window = self.window.clone();
        row.connect_activate(move |_| {
            window.set_visible(false);
            sender.emit(AppMsg::RunSearch(q.clone()));
        });
        self.list.append(&row);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Developer,
    Either,
    Topic,
}

fn search_intent(term: &str) -> Intent {
    let trimmed = term.trim();
    if trimmed.starts_with('@') {
        return Intent::Developer;
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() >= 2 && words.len() <= 3 && words.iter().all(|word| looks_like_name_word(word)) {
        return Intent::Either;
    }
    if words.len() > 1 {
        return Intent::Topic;
    }
    if looks_like_handle(trimmed) {
        return Intent::Developer;
    }
    Intent::Either
}

fn looks_like_name_word(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_uppercase() && chars.all(|c| c.is_alphabetic() || c == '\'' || c == '-')
}

fn looks_like_handle(word: &str) -> bool {
    word.len() <= 12
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !is_dictionary_shaped(word)
}

fn is_dictionary_shaped(word: &str) -> bool {
    word.len() >= 6 && word.chars().all(|c| c.is_ascii_lowercase())
}

fn hint(key: &str, label: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let kbd = gtk::Label::new(Some(key));
    kbd.add_css_class("dn-kbd");
    kbd.set_valign(gtk::Align::Center);
    row.append(&kbd);
    let text = gtk::Label::new(Some(label));
    text.add_css_class("dn-muted");
    row.append(&text);
    row
}

fn omnibox_skeleton_row() -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.add_css_class("dn-omnibox-row");
    inner.add_css_class("dn-skeleton");
    let avatar = bone_circle(36);
    avatar.set_halign(gtk::Align::Start);
    inner.append(&avatar);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 8);
    col.set_hexpand(true);
    col.append(&skeleton_bars(&[0.4, 0.7], 12, 8));
    inner.append(&col);
    row.set_child(Some(&inner));
    row
}

fn omnibox_heading_row(icon: Option<&str>, title: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    inner.add_css_class("dn-omnibox-heading");
    if let Some(name) = icon {
        inner.append(&named_icon(name, 14));
    }
    let label = gtk::Label::new(Some(title));
    label.add_css_class("dn-mono");
    label.add_css_class("dn-muted");
    label.set_xalign(0.0);
    inner.append(&label);
    row.set_child(Some(&inner));
    row
}

fn select_first_activatable(list: &gtk::ListBox) {
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        if row.is_activatable() {
            list.select_row(Some(&row));
            return;
        }
        index += 1;
    }
}

fn move_omnibox_selection(list: &gtk::ListBox, step: i32) {
    let selected = list.selected_row().map(|row| row.index()).unwrap_or(-1);
    let mut index = selected + step;
    loop {
        let Some(row) = list.row_at_index(index) else {
            return;
        };
        if row.is_activatable() {
            list.select_row(Some(&row));
            return;
        }
        index += step;
    }
}

const MAX_ORG_MEMBERS: usize = 256;

pub fn remote_settings_button(sender: Sender<AppMsg>) -> gtk::MenuButton {
    let button = gtk::MenuButton::new();
    button.add_css_class("flat");
    button.add_css_class("dn-icon-btn");
    button.set_icon_name("dn-settings-2-symbolic");
    button.set_tooltip_text(Some("Remote settings"));
    button.set_always_show_arrow(false);
    pointer(&button);
    fill_remote_settings(&button, None, sender);
    button
}

pub fn fill_remote_settings(
    button: &gtk::MenuButton,
    remotes: Option<&RemotesSettings>,
    sender: Sender<AppMsg>,
) {
    button.set_visible(remotes.is_some());
    let Some(remotes) = remotes else {
        button.set_popover(None::<&gtk::Popover>);
        return;
    };
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    popover.add_css_class("dn-remote-settings");
    let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
    list.set_margin_top(8);
    list.set_margin_bottom(8);
    list.set_margin_start(8);
    list.set_margin_end(8);
    list.set_width_request(260);
    let from = if remotes.everyone {
        remotes.from.as_str()
    } else {
        "following"
    };
    let pull_receipts = remotes.pull_receipts;
    if remotes.everyone {
        let legend = gtk::Label::new(Some("who can push to you"));
        legend.add_css_class("dn-mono");
        legend.add_css_class("dn-muted");
        legend.set_xalign(0.0);
        list.append(&legend);
        let mut group: Option<gtk::CheckButton> = None;
        for (value, label) in [("following", "People you follow"), ("everyone", "Everyone")] {
            let radio = gtk::CheckButton::with_label(label);
            pointer(&radio);
            if let Some(leader) = &group {
                radio.set_group(Some(leader));
            } else {
                group = Some(radio.clone());
            }
            radio.set_active(from == value);
            let chosen = value.to_owned();
            let sender = sender.clone();
            radio.connect_toggled(move |btn| {
                if btn.is_active() {
                    sender.emit(AppMsg::SetRemoteFrom(chosen.clone()));
                }
            });
            list.append(&radio);
        }
        let hint = gtk::Label::new(Some(if remotes.requests {
            "Anyone else lands in Fetched until you merge them. Requests already fetched stay there."
        } else {
            "Anyone else can push to you once you follow them."
        }));
        hint.add_css_class("dn-muted");
        hint.set_wrap(true);
        hint.set_xalign(0.0);
        hint.set_max_width_chars(32);
        list.append(&hint);
        list.append(&menu_separator());
    }
    let share = gtk::CheckButton::with_label("Share pulls");
    pointer(&share);
    share.set_active(pull_receipts);
    share.connect_toggled({
        let sender = sender.clone();
        move |btn| sender.emit(AppMsg::SetPullReceipts(btn.is_active()))
    });
    list.append(&share);
    let share_hint = gtk::Label::new(Some(
        "When off, nobody sees when you pull their messages, and you don't see when they pull yours.",
    ));
    share_hint.add_css_class("dn-muted");
    share_hint.set_wrap(true);
    share_hint.set_xalign(0.0);
    share_hint.set_max_width_chars(32);
    list.append(&share_hint);
    list.append(&menu_separator());
    list.append(&user_menu_item(
        "dn-settings-2-symbolic",
        "Turn remotes off in settings",
        {
            let sender = sender.clone();
            move || sender.emit(AppMsg::OpenSettings)
        },
        &popover,
    ));
    popover.set_child(Some(&list));
    button.set_popover(Some(&popover));
}

pub struct ChatDock {
    pub root: gtk::Box,
    pub list: gtk::ListBox,
    body: gtk::Revealer,
    ahead: gtk::Label,
    expand: gtk::Button,
}

impl ChatDock {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("dn-chat-dock");
        root.set_halign(gtk::Align::End);
        root.set_valign(gtk::Align::End);
        root.set_hexpand(false);
        root.set_vexpand(false);
        root.set_margin_end(24);
        root.set_width_request(360);
        root.set_visible(false);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("dn-chat-dock-header");
        let title = gtk::Label::new(Some("Remotes"));
        title.add_css_class("dn-name");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        header.append(&title);
        let ahead = gtk::Label::new(None);
        ahead.add_css_class("dn-ahead");
        ahead.set_visible(false);
        header.append(&ahead);

        let compose = icon_only_button("dn-square-pen-symbolic", "New remote", false);
        compose.connect_clicked({
            let sender = sender.clone();
            move |_| sender.emit(AppMsg::PickRemote)
        });
        header.append(&compose);
        let maximize = icon_only_button("dn-arrow-up-right-symbolic", "Open in Remotes", false);
        maximize.connect_clicked({
            let sender = sender.clone();
            move |_| sender.emit(AppMsg::Select(Nav::Remotes))
        });
        header.append(&maximize);
        let expand = icon_only_button("dn-arrow-up-symbolic", "Expand", false);
        expand.connect_clicked({
            let sender = sender.clone();
            move |_| sender.emit(AppMsg::ToggleDockExpand)
        });
        header.append(&expand);
        let close = icon_only_button("dn-x-symbolic", "Undock", false);
        close.connect_clicked({
            let sender = sender.clone();
            move |_| sender.emit(AppMsg::ToggleChatDock)
        });
        header.append(&close);
        root.append(&header);

        let body = gtk::Revealer::new();
        body.set_transition_type(gtk::RevealerTransitionType::SlideUp);
        body.set_reveal_child(false);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_min_content_height(360);
        scroll.set_hexpand(true);
        scroll.set_vexpand(true);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.set_activate_on_single_click(true);
        list.set_hexpand(true);
        scroll.set_child(Some(&list));
        body.set_child(Some(&scroll));
        root.append(&body);

        Self {
            root,
            list,
            body,
            ahead,
            expand,
        }
    }

    pub fn sync(&self, docked: bool, expanded: bool, unread: i64) {
        self.root.set_visible(docked);
        self.body.set_reveal_child(expanded);
        self.body.set_visible(expanded);
        self.root
            .set_size_request(360, if expanded { 480 } else { 48 });
        if unread > 0 {
            self.ahead.set_label(&format!("{unread} ahead"));
            self.ahead.set_visible(true);
        } else {
            self.ahead.set_visible(false);
        }
        self.expand
            .set_tooltip_text(Some(if expanded { "Minimize" } else { "Expand" }));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    Remote,
    Org,
    Share,
}

pub struct PeoplePicker {
    pub window: gtk::Window,
    entry: gtk::Entry,
    name_entry: gtk::Entry,
    chips: gtk::Box,
    create: gtk::Button,
    status: gtk::Label,
    list: gtk::ListBox,
    kind: Rc<Cell<PickerKind>>,
    selected: Rc<RefCell<Vec<User>>>,
    share_commit_id: Rc<RefCell<Option<String>>>,
    sender: Sender<AppMsg>,
}

impl PeoplePicker {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        let window = gtk::Window::new();
        window.set_modal(true);
        window.set_default_width(420);
        window.set_hide_on_close(true);
        window.add_css_class("dn-omnibox");

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let name_entry = gtk::Entry::new();
        name_entry.set_placeholder_text(Some("Org name (optional)"));
        name_entry.add_css_class("dn-omnibox-entry");
        name_entry.set_margin_start(16);
        name_entry.set_margin_end(16);
        name_entry.set_margin_top(12);
        root.append(&name_entry);

        let chips = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        chips.add_css_class("dn-org-chips");
        chips.set_margin_start(16);
        chips.set_margin_end(16);
        chips.set_margin_top(8);
        root.append(&chips);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("dn-omnibox-header");
        header.append(&named_icon("dn-search-symbolic", 20));
        let entry = gtk::Entry::new();
        entry.set_placeholder_text(Some("Search names or @handles"));
        entry.set_hexpand(true);
        entry.set_max_length(100);
        entry.add_css_class("dn-omnibox-entry");
        header.append(&entry);
        root.append(&header);

        let status = gtk::Label::new(None);
        status.add_css_class("dn-omnibox-status");
        status.add_css_class("dn-mono");
        status.add_css_class("dn-muted");
        status.set_xalign(0.0);
        status.set_visible(false);
        root.append(&status);

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_min_content_height(80);
        scroll.set_max_content_height(360);
        scroll.set_propagate_natural_height(true);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        list.add_css_class("dn-omnibox-list");
        scroll.set_child(Some(&list));
        root.append(&scroll);

        let create = gtk::Button::with_label("Create org");
        create.add_css_class("suggested-action");
        create.set_margin_start(16);
        create.set_margin_end(16);
        create.set_margin_top(8);
        create.set_margin_bottom(12);
        pointer(&create);
        root.append(&create);
        window.set_child(Some(&root));

        let kind = Rc::new(Cell::new(PickerKind::Remote));
        let selected = Rc::new(RefCell::new(Vec::<User>::new()));
        let share_commit_id = Rc::new(RefCell::new(None));
        let keys = gtk::EventControllerKey::new();
        let win_keys = window.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                win_keys.set_visible(false);
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        entry.add_controller(keys);
        entry.connect_changed({
            let sender = sender.clone();
            move |entry| sender.emit(AppMsg::PeopleQuery(entry.text().to_string()))
        });
        create.connect_clicked({
            let sender = sender.clone();
            let selected = selected.clone();
            let name_entry = name_entry.clone();
            move |_| {
                let members = selected
                    .borrow()
                    .iter()
                    .map(|user| user.username.clone())
                    .collect();
                sender.emit(AppMsg::CreateOrg {
                    name: name_entry.text().trim().to_string(),
                    members,
                });
            }
        });

        Self {
            window,
            entry,
            name_entry,
            chips,
            create,
            status,
            list,
            kind,
            selected,
            share_commit_id,
            sender,
        }
    }

    pub fn open_remote(&self) {
        self.share_commit_id.borrow_mut().take();
        self.open(PickerKind::Remote);
    }

    pub fn open_org(&self) {
        self.share_commit_id.borrow_mut().take();
        self.open(PickerKind::Org);
    }

    pub fn open_share(&self, commit_id: String) {
        *self.share_commit_id.borrow_mut() = Some(commit_id);
        self.open(PickerKind::Share);
    }

    pub fn close(&self) {
        self.window.set_visible(false);
        self.share_commit_id.borrow_mut().take();
    }

    pub fn clear_results(&self) {
        clear_list(&self.list);
    }

    fn open(&self, kind: PickerKind) {
        self.kind.set(kind);
        self.selected.borrow_mut().clear();
        self.refresh_chips();
        self.entry.set_text("");
        self.name_entry.set_text("");
        self.name_entry.set_visible(kind == PickerKind::Org);
        self.chips.set_visible(kind == PickerKind::Org);
        self.create.set_visible(kind == PickerKind::Org);
        self.window.set_title(Some(match kind {
            PickerKind::Remote => "New remote",
            PickerKind::Org => "New org",
            PickerKind::Share => "Send commit in Remotes",
        }));
        self.entry.set_placeholder_text(Some(match kind {
            PickerKind::Share => "Find a developer",
            _ => "Search names or @handles",
        }));
        self.set_status(Some("Type a name or @handle"));
        clear_list(&self.list);
        if adw_is_dark() {
            self.window.add_css_class("dark");
        } else {
            self.window.remove_css_class("dark");
        }
        self.window.present();
        self.entry.grab_focus();
    }

    pub fn kind_for(&self) -> &'static str {
        match self.kind.get() {
            PickerKind::Remote => "remote",
            PickerKind::Org => "org",
            PickerKind::Share => "share",
        }
    }

    pub fn set_status(&self, text: Option<&str>) {
        match text {
            Some(text) => {
                self.status.set_label(text);
                self.status.set_visible(true);
            }
            None => self.status.set_visible(false),
        }
    }

    pub fn show_skeletons(&self) {
        self.set_status(None);
        clear_list(&self.list);
        for _ in 0..3 {
            self.list.append(&omnibox_skeleton_row());
        }
    }

    pub fn show_people(&self, me_id: Option<&str>, people: &[RemoteCandidate]) {
        clear_list(&self.list);
        let selected = self.selected.borrow();
        let mut shown = 0;
        for candidate in people {
            if me_id == Some(candidate.user.id.as_str()) {
                continue;
            }
            if selected.iter().any(|user| user.id == candidate.user.id) {
                continue;
            }
            self.list.append(&self.person_row(candidate));
            shown += 1;
        }
        drop(selected);
        if shown == 0 {
            self.set_status(Some("fatal: nothing matches"));
        } else {
            self.set_status(None);
        }
    }

    fn person_row(&self, candidate: &RemoteCandidate) -> gtk::ListBoxRow {
        let row = gtk::ListBoxRow::new();
        let pickable = candidate.pickable();
        row.set_activatable(pickable);
        row.set_sensitive(pickable);
        let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        inner.add_css_class("dn-omnibox-row");
        inner.append(&avatar_widget(Some(&candidate.user), 36, false));
        let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
        col.set_hexpand(true);
        let names = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let name = gtk::Label::new(Some(candidate.user.display_name()));
        name.add_css_class("dn-name");
        name.set_ellipsize(pango::EllipsizeMode::End);
        names.append(&name);
        let handle = gtk::Label::new(Some(&format!("@{}", candidate.user.username)));
        handle.add_css_class("dn-handle");
        handle.set_ellipsize(pango::EllipsizeMode::End);
        names.append(&handle);
        col.append(&names);
        if let Some(reason) = candidate.reason.as_deref().filter(|text| !text.is_empty()) {
            let why = gtk::Label::new(Some(reason));
            why.add_css_class("dn-muted");
            why.set_xalign(0.0);
            why.set_ellipsize(pango::EllipsizeMode::End);
            col.append(&why);
        }
        inner.append(&col);
        row.set_child(Some(&inner));
        let user = candidate.user.clone();
        let kind = self.kind.clone();
        let selected = self.selected.clone();
        let share_commit_id = self.share_commit_id.clone();
        let sender = self.sender.clone();
        let window = self.window.clone();
        let chips = self.chips.clone();
        let list = self.list.clone();
        row.connect_activate(move |row| match kind.get() {
            PickerKind::Remote => {
                window.set_visible(false);
                sender.emit(AppMsg::OpenThread(ThreadRef::Direct {
                    username: user.username.clone(),
                }));
            }
            PickerKind::Share => {
                let Some(commit_id) = share_commit_id.borrow().clone() else {
                    return;
                };
                window.set_visible(false);
                share_commit_id.borrow_mut().take();
                confirm_share_commit(user.username.clone(), commit_id, sender.clone());
            }
            PickerKind::Org => {
                let mut members = selected.borrow_mut();
                if members.len() >= MAX_ORG_MEMBERS {
                    return;
                }
                if members.iter().all(|member| member.id != user.id) {
                    members.push(user.clone());
                }
                drop(members);
                list.remove(row);
                refresh_org_chips(&chips, &selected, &sender);
            }
        });
        row
    }

    fn refresh_chips(&self) {
        refresh_org_chips(&self.chips, &self.selected, &self.sender);
    }
}

fn refresh_org_chips(chips: &gtk::Box, selected: &Rc<RefCell<Vec<User>>>, sender: &Sender<AppMsg>) {
    while let Some(child) = chips.first_child() {
        chips.remove(&child);
    }
    let members = selected.borrow().clone();
    chips.set_visible(!members.is_empty());
    for user in members {
        let chip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        chip.add_css_class("dn-org-chip");
        let label = gtk::Label::new(Some(&format!("@{}", user.username)));
        chip.append(&label);
        let remove = icon_only_button("dn-x-symbolic", "Remove", false);
        let selected = selected.clone();
        let chips_for_remove = chips.clone();
        let sender = sender.clone();
        let id = user.id.clone();
        remove.connect_clicked(move |_| {
            selected.borrow_mut().retain(|member| member.id != id);
            refresh_org_chips(&chips_for_remove, &selected, &sender);
        });
        chip.append(&remove);
        chips.append(&chip);
    }
}

pub struct EmojiSuggest {
    popover: gtk::Popover,
    list: gtk::ListBox,
    items: Rc<RefCell<Vec<emoji::Suggestion>>>,
    open: Rc<Cell<bool>>,
    view: RefCell<Option<gtk::TextView>>,
}

impl EmojiSuggest {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        let popover = gtk::Popover::new();
        popover.set_autohide(true);
        popover.set_has_arrow(true);
        popover.set_position(gtk::PositionType::Bottom);
        popover.set_can_focus(false);
        popover.add_css_class("dn-emoji");

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        list.set_can_focus(false);
        list.add_css_class("dn-emoji-list");
        list.set_activate_on_single_click(true);
        popover.set_child(Some(&list));

        let items = Rc::new(RefCell::new(Vec::<emoji::Suggestion>::new()));
        list.connect_row_activated({
            let items = items.clone();
            let sender = sender.clone();
            move |_, row| {
                let index = row.index() as usize;
                if let Some(item) = items.borrow().get(index) {
                    sender.emit(AppMsg::EmojiChosen(item.emoji.clone()));
                }
            }
        });

        let open = Rc::new(Cell::new(false));
        popover.connect_closed({
            let open = open.clone();
            move |_| open.set(false)
        });

        Self {
            popover,
            list,
            items,
            open,
            view: RefCell::new(None),
        }
    }

    pub fn open_flag(&self) -> Rc<Cell<bool>> {
        self.open.clone()
    }

    pub fn show(&self, view: &gtk::TextView, query: &str, items: &[emoji::Suggestion]) {
        if items.is_empty() {
            self.hide();
            return;
        }
        ensure_popover_parent(&self.popover, view);
        *self.view.borrow_mut() = Some(view.clone());
        *self.items.borrow_mut() = items.to_vec();
        clear_list(&self.list);
        for (index, item) in items.iter().enumerate() {
            let row = emoji_row(item, query);
            self.list.append(&row);
            if index == 0 {
                self.list.select_row(Some(&row));
            }
        }
        if let Some(rect) = cursor_rect(view) {
            self.popover.set_pointing_to(Some(&rect));
        }
        if !self.popover.is_visible() {
            self.popover.popup();
        }
        self.open.set(true);
    }

    pub fn hide(&self) {
        if self.popover.is_visible() {
            self.popover.popdown();
        }
        self.open.set(false);
        self.view.borrow_mut().take();
        self.items.borrow_mut().clear();
    }

    pub fn move_selection(&self, step: i32) {
        let count = self.items.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let current = self.list.selected_row().map(|row| row.index()).unwrap_or(0);
        let next = (current + step).rem_euclid(count);
        if let Some(row) = self.list.row_at_index(next) {
            self.list.select_row(Some(&row));
        }
    }

    pub fn active_emoji(&self) -> Option<String> {
        let index = self.list.selected_row()?.index() as usize;
        self.items
            .borrow()
            .get(index)
            .map(|item| item.emoji.clone())
    }

    pub fn view(&self) -> Option<gtk::TextView> {
        self.view.borrow().clone()
    }
}

#[derive(Clone)]
enum MentionChoice {
    User(Box<User>),
    Organization(Box<Organization>),
}

impl MentionChoice {
    fn handle(&self) -> &str {
        match self {
            Self::User(user) => &user.username,
            Self::Organization(organization) => &organization.handle,
        }
    }
}

pub struct MentionSuggest {
    popover: gtk::Popover,
    list: gtk::ListBox,
    items: Rc<RefCell<Vec<MentionChoice>>>,
    open: Rc<Cell<bool>>,
    view: RefCell<Option<gtk::TextView>>,
}

impl MentionSuggest {
    pub fn new(sender: Sender<AppMsg>) -> Self {
        let popover = gtk::Popover::new();
        popover.set_autohide(true);
        popover.set_has_arrow(true);
        popover.set_position(gtk::PositionType::Bottom);
        popover.set_can_focus(false);
        popover.add_css_class("dn-emoji");
        popover.add_css_class("dn-mentions");

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        list.set_can_focus(false);
        list.add_css_class("dn-emoji-list");
        list.set_activate_on_single_click(true);
        popover.set_child(Some(&list));

        let items = Rc::new(RefCell::new(Vec::<MentionChoice>::new()));
        list.connect_row_activated({
            let items = items.clone();
            let sender = sender.clone();
            move |_, row| {
                let index = row.index() as usize;
                if let Some(item) = items.borrow().get(index) {
                    sender.emit(AppMsg::MentionChosen(item.handle().to_owned()));
                }
            }
        });

        let open = Rc::new(Cell::new(false));
        popover.connect_closed({
            let open = open.clone();
            move |_| open.set(false)
        });

        Self {
            popover,
            list,
            items,
            open,
            view: RefCell::new(None),
        }
    }

    pub fn open_flag(&self) -> Rc<Cell<bool>> {
        self.open.clone()
    }

    pub fn prepare(&self, view: &gtk::TextView) {
        ensure_popover_parent(&self.popover, view);
        *self.view.borrow_mut() = Some(view.clone());
    }

    pub fn show(&self, view: &gtk::TextView, query: &str, suggestions: &MentionSuggestions) {
        let mut items = Vec::new();
        items.extend(
            suggestions
                .users
                .iter()
                .cloned()
                .map(|user| MentionChoice::User(Box::new(user))),
        );
        items.extend(
            suggestions
                .organizations
                .iter()
                .cloned()
                .map(|organization| MentionChoice::Organization(Box::new(organization))),
        );
        if items.is_empty() {
            self.hide();
            return;
        }
        ensure_popover_parent(&self.popover, view);
        *self.view.borrow_mut() = Some(view.clone());
        *self.items.borrow_mut() = items;
        clear_list(&self.list);
        for (index, item) in self.items.borrow().iter().enumerate() {
            let row = mention_row(item, query);
            self.list.append(&row);
            if index == 0 {
                self.list.select_row(Some(&row));
            }
        }
        if let Some(rect) = cursor_rect(view) {
            self.popover.set_pointing_to(Some(&rect));
        }
        if !self.popover.is_visible() {
            self.popover.popup();
        }
        self.open.set(true);
    }

    pub fn hide(&self) {
        if self.popover.is_visible() {
            self.popover.popdown();
        }
        self.open.set(false);
        self.view.borrow_mut().take();
        self.items.borrow_mut().clear();
    }

    pub fn move_selection(&self, step: i32) {
        let count = self.items.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let current = self.list.selected_row().map(|row| row.index()).unwrap_or(0);
        let next = (current + step).rem_euclid(count);
        if let Some(row) = self.list.row_at_index(next) {
            self.list.select_row(Some(&row));
        }
    }

    pub fn active_handle(&self) -> Option<String> {
        let index = self.list.selected_row()?.index() as usize;
        self.items
            .borrow()
            .get(index)
            .map(|item| item.handle().to_owned())
    }

    pub fn view(&self) -> Option<gtk::TextView> {
        self.view.borrow().clone()
    }
}

fn mention_row(item: &MentionChoice, query: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("dn-emoji-row");
    row.set_activatable(true);
    pointer(&row);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    match item {
        MentionChoice::User(user) => {
            inner.append(&avatar_widget(Some(user.as_ref()), 24, false));
            let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let name = gtk::Label::new(Some(user.display_name()));
            name.add_css_class("dn-name");
            name.set_xalign(0.0);
            col.append(&name);
            let handle = gtk::Label::new(None);
            handle.set_use_markup(true);
            handle.set_markup(&format!("@{}", highlighted_query(&user.username, query)));
            handle.add_css_class("dn-handle");
            handle.set_xalign(0.0);
            col.append(&handle);
            inner.append(&col);
        }
        MentionChoice::Organization(organization) => {
            inner.append(&org_avatar_widget(organization.as_ref(), 24, false));
            let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let name = gtk::Label::new(Some(organization.display_name()));
            name.add_css_class("dn-name");
            name.set_xalign(0.0);
            col.append(&name);
            let handle = gtk::Label::new(None);
            handle.set_use_markup(true);
            handle.set_markup(&format!(
                "@{}",
                highlighted_query(&organization.handle, query)
            ));
            handle.add_css_class("dn-handle");
            handle.set_xalign(0.0);
            col.append(&handle);
            inner.append(&col);
        }
    }
    row.set_child(Some(&inner));
    row
}

fn highlighted_query(text: &str, query: &str) -> String {
    let escape = |value: &str| {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    if query.is_empty() {
        return escape(text);
    }
    let lower = text.to_ascii_lowercase();
    let needle = query.to_ascii_lowercase();
    if let Some(index) = lower.find(&needle) {
        let end = index + query.len().min(text.len() - index);
        format!(
            "{}<b>{}</b>{}",
            escape(&text[..index]),
            escape(&text[index..end]),
            escape(&text[end..])
        )
    } else {
        escape(text)
    }
}

fn ensure_popover_parent(popover: &gtk::Popover, view: &gtk::TextView) {
    if popover.parent().as_ref() == Some(view.upcast_ref()) {
        return;
    }
    if popover.parent().is_some() {
        popover.unparent();
    }
    popover.set_parent(view);
}

fn cursor_rect(view: &gtk::TextView) -> Option<gtk::gdk::Rectangle> {
    let buf = view.buffer();
    let iter = buf.iter_at_offset(buf.cursor_position());
    let loc = view.iter_location(&iter);
    let (x, y) = view.buffer_to_window_coords(gtk::TextWindowType::Widget, loc.x(), loc.y());
    Some(gtk::gdk::Rectangle::new(
        x,
        y,
        loc.width().max(1),
        loc.height().max(1),
    ))
}

fn emoji_row(item: &emoji::Suggestion, query: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("dn-emoji-row");
    row.set_activatable(true);
    pointer(&row);
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let glyph = gtk::Label::new(Some(&item.emoji));
    glyph.add_css_class("dn-emoji-char");
    glyph.set_width_chars(2);
    inner.append(&glyph);
    let name = gtk::Label::new(None);
    name.set_use_markup(true);
    name.set_markup(&emoji::highlighted_shortcode(&item.name, query));
    name.add_css_class("dn-emoji-name");
    name.add_css_class("dn-mono");
    name.set_xalign(0.0);
    name.set_hexpand(true);
    inner.append(&name);
    row.set_child(Some(&inner));
    row
}

#[cfg(test)]
mod last_visit_tests {
    use super::*;

    fn commit(id: &str, at: &str, author: &str) -> Commit {
        Commit {
            id: id.to_owned(),
            user_id: Some(author.to_owned()),
            created_at: DateTime::parse_from_rfc3339(at)
                .ok()
                .map(|dt| dt.with_timezone(&Utc)),
            ..Default::default()
        }
    }

    #[test]
    fn latest_search_keeps_the_past_week_newest_first() {
        let now = DateTime::parse_from_rfc3339("2026-11-06T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let commits = [
            commit("old", "2026-10-01T00:00:00Z", "ada"),
            commit("mid", "2026-11-02T00:00:00Z", "ada"),
            commit("new", "2026-11-05T12:00:00Z", "ada"),
        ];
        let latest = commits_from_the_past_week(&commits, now);
        assert_eq!(
            latest
                .iter()
                .map(|commit| commit.id.as_str())
                .collect::<Vec<_>>(),
            ["new", "mid"]
        );
    }

    #[test]
    fn marks_first_already_seen_commit_when_others_posted() {
        let commits = [
            commit("new", "2026-10-26T12:00:00Z", "alice"),
            commit("seen", "2026-10-26T10:00:00Z", "bob"),
        ];
        assert_eq!(
            last_visit_id(&commits, Some("2026-10-26T11:00:00Z"), Some("me")).as_deref(),
            Some("seen")
        );
    }

    #[test]
    fn hides_marker_when_only_own_commits_are_new() {
        let commits = [
            commit("mine", "2026-10-26T12:00:00Z", "me"),
            commit("seen", "2026-10-26T10:00:00Z", "bob"),
        ];
        assert_eq!(
            last_visit_id(&commits, Some("2026-10-26T11:00:00Z"), Some("me")),
            None
        );
    }

    #[test]
    fn hides_marker_without_a_previous_visit() {
        let commits = [commit("new", "2026-10-26T12:00:00Z", "alice")];
        assert_eq!(last_visit_id(&commits, None, Some("me")), None);
    }
}

#[cfg(test)]
mod remotes_header_tests {
    use super::*;

    #[test]
    fn org_header_names_the_member_count() {
        assert_eq!(org_thread_meta(0), "org · – members");
        assert_eq!(org_thread_meta(1), "org · 1 members");
        assert_eq!(org_thread_meta(3), "org · 3 members");
    }

    #[test]
    fn pinned_banner_names_the_count() {
        assert_eq!(pinned_banner_label(1), "pinned · 1");
        assert_eq!(pinned_banner_label(3), "pinned · 3");
    }

    #[test]
    fn pinned_snippet_falls_back_to_images() {
        assert_eq!(
            message_snippet(&Message {
                body: Some(" keep this ".into()),
                ..Message::default()
            }),
            "keep this"
        );
        assert_eq!(
            message_snippet(&Message {
                images: vec![MessageImage::default()],
                ..Message::default()
            }),
            "Image"
        );
        assert_eq!(
            message_snippet(&Message {
                images: vec![MessageImage::default(), MessageImage::default()],
                ..Message::default()
            }),
            "2 images"
        );
    }

    #[test]
    fn org_status_follows_the_latest_message() {
        let mine = Message {
            id: 1,
            user_id: Some("me".into()),
            ..Message::default()
        };
        let theirs = Message {
            id: 2,
            user_id: Some("ada".into()),
            ..Message::default()
        };
        let ping = Message {
            id: 3,
            user_id: Some("ada".into()),
            event: Some("ping".into()),
            ..Message::default()
        };
        let messages = [mine.clone(), theirs.clone(), ping];
        assert_eq!(status_message_id(&messages, Some("me"), true), Some(2));
        assert_eq!(status_message_id(&messages, Some("me"), false), Some(1));
        assert_eq!(last_mine_id(&messages, Some("me")), Some(1));
    }

    #[test]
    fn reaction_chips_group_in_first_seen_order() {
        let chips = summarize_reactions(
            &[
                MessageReaction {
                    user_id: "ada".into(),
                    emoji: "❤️".into(),
                },
                MessageReaction {
                    user_id: "me".into(),
                    emoji: "😂".into(),
                },
                MessageReaction {
                    user_id: "me".into(),
                    emoji: "❤️".into(),
                },
            ],
            Some("me"),
        );
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].emoji, "❤️");
        assert_eq!(chips[0].count, 2);
        assert!(chips[0].is_mine);
        assert_eq!(chips[1].emoji, "😂");
        assert_eq!(chips[1].count, 1);
        assert!(chips[1].is_mine);
    }
}

#[cfg(test)]
mod thread_link_tests {
    use super::*;

    #[test]
    fn show_thread_on_posts_with_multiple_replies() {
        let many = Commit {
            replies_count: Some(2),
            ..Default::default()
        };
        assert!(shows_thread_link(&many, CommitChrome::default()));
        assert!(!shows_thread_link(
            &many,
            CommitChrome {
                focused: true,
                ..CommitChrome::default()
            }
        ));
        let one = Commit {
            replies_count: Some(1),
            ..Default::default()
        };
        assert!(!shows_thread_link(&one, CommitChrome::default()));
    }

    #[test]
    fn show_thread_on_continuation_posts() {
        let continuation = Commit {
            continuation_id: Some("01a18555-f4b6-7354-a83f-fd785fc06cfc".into()),
            replies_count: Some(0),
            ..Default::default()
        };
        assert!(shows_thread_link(&continuation, CommitChrome::default()));
        assert!(!shows_thread_link(
            &continuation,
            CommitChrome {
                focused: true,
                ..CommitChrome::default()
            }
        ));
    }

    #[test]
    fn show_thread_on_board_matching_replies() {
        let reply = Commit {
            parent_id: Some("01a18555-f4b6-7354-a83f-fd785fc06cfc".into()),
            replies_count: Some(0),
            ..Default::default()
        };
        assert!(shows_thread_link(&reply, CommitChrome::default()));
        assert!(!shows_thread_link(
            &reply,
            CommitChrome {
                depth: 1,
                ..CommitChrome::default()
            }
        ));
    }

    #[test]
    fn hide_thread_link_on_deleted_posts() {
        let deleted = Commit {
            replies_count: Some(4),
            deleted_at: DateTime::parse_from_rfc3339("2026-10-26T12:00:00Z")
                .ok()
                .map(|dt| dt.with_timezone(&Utc)),
            ..Default::default()
        };
        assert!(!shows_thread_link(&deleted, CommitChrome::default()));
    }
}

#[cfg(test)]
mod badge_tests {
    use super::*;

    #[test]
    fn caps_counts_above_ninety_nine() {
        assert_eq!(badge_text(0), "0");
        assert_eq!(badge_text(3), "3");
        assert_eq!(badge_text(99), "99");
        assert_eq!(badge_text(100), "99+");
    }

    #[test]
    fn profile_bar_names_the_commit_count() {
        assert_eq!(commits_label(0), "0 commits");
        assert_eq!(commits_label(1), "1 commit");
        assert_eq!(commits_label(33), "33 commits");
        assert_eq!(commits_label(355), "355 commits");
    }

    #[test]
    fn shows_every_unlocked_badge_when_the_row_is_wide_enough() {
        let widths = [80, 90, 70, 110];
        assert_eq!(visible_badge_count(&widths, 48, 400), 4);
        assert_eq!(badge_more_label(0), "+0 more");
    }

    #[test]
    fn reserves_room_for_plus_more_when_badges_overflow() {
        let widths = [80, 80, 80, 80];
        // 80+8+80+8+80 = 256, plus 8+48 for "+N more" = 312, which fits in 320.
        // The fourth chip would need 320 + 8 + 80.
        assert_eq!(visible_badge_count(&widths, 48, 320), 3);
        assert_eq!(badge_more_label(1), "+1 more");
        assert_eq!(badge_more_label(7), "+7 more");
    }

    #[test]
    fn hides_every_chip_when_even_one_plus_more_cannot_fit() {
        assert_eq!(visible_badge_count(&[80, 80], 48, 40), 0);
        assert_eq!(visible_badge_count(&[], 48, 400), 0);
        assert_eq!(visible_badge_count(&[80], 48, 1), 0);
    }

    #[test]
    fn badge_hover_names_progress_the_way_the_web_tooltip_does() {
        let unlocked = Badge {
            name: "First commit".into(),
            description: "Ship one.".into(),
            unlocked: true,
            ..Default::default()
        };
        assert_eq!(
            badge_hover_copy(&unlocked),
            ("First commit ✓".into(), "Ship one.".into())
        );
        let locked = Badge {
            name: "Streak".into(),
            description: "Keep going.".into(),
            progress: 2,
            target: 7,
            ..Default::default()
        };
        assert_eq!(
            badge_hover_copy(&locked),
            ("Streak (2/7)".into(), "Keep going.".into())
        );
    }

    #[test]
    fn hover_ring_uses_the_lane_hex_not_commit_blue() {
        let css = hex_tone_css("#9c36b5", "dn-hex-9c36b5");
        assert!(css.contains("border-color: #9c36b5"));
        assert!(css.contains(".dn-name.dn-lane-name.dn-hex-9c36b5 { color: #9c36b5; }"));
        assert!(css.contains(".dn-notif-node.dn-hex-9c36b5 { border-color: #9c36b5; }"));
        assert!(css.contains(".dn-notif-icon.dn-hex-9c36b5 { color: #9c36b5; }"));
        assert!(!css.contains("@dn_primary"));
        assert!(css.contains("button.dn-badge-chip:hover .dn-badge.unlocked.dn-hex-9c36b5"));
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[test]
    fn summary_keeps_the_count_apart_from_the_window() {
        assert_eq!(
            activity_summary_copy(33, "in the last 30 days"),
            ("33".into(), "commits in the last 30 days".into())
        );
        assert_eq!(
            activity_summary_copy(1, "in the last 24 hours"),
            ("1".into(), "commit in the last 24 hours".into())
        );
    }

    #[test]
    fn hovering_a_cell_matches_commits_from_that_period() {
        assert_eq!(
            activity_period("2026-10-15T13:02:44Z", "day"),
            "2026-10-15T13"
        );
        assert_eq!(activity_period("2026-10-15", "year"), "2026-10-15");
        assert!(created_in_period("2026-10-15T13:02:44Z", "2026-10-15T13"));
        assert!(created_in_period("2026-10-15T13:02:44Z", "2026-10-15"));
        assert!(!created_in_period("2026-10-16T13:02:44Z", "2026-10-15"));
        assert_eq!(period_class("2026-10-15T13"), "dn-on-2026-10-15T13");
    }

    fn created_in_period(created: &str, period: &str) -> bool {
        created.starts_with(period)
    }
}

#[cfg(test)]
mod profile_icon_tests {
    use super::*;

    #[test]
    fn clock_time_is_hours_and_minutes() {
        let at = DateTime::parse_from_rfc3339("2026-10-28T12:34:56Z")
            .unwrap()
            .with_timezone(&Utc);
        let stamp = clock_time(Some(at));
        assert!(
            stamp.chars().filter(|ch| *ch == ':').count() == 1
                && (stamp.ends_with(" AM") || stamp.ends_with(" PM")),
            "unexpected clock time {stamp}"
        );
    }

    #[test]
    fn bubble_cap_is_three_quarters_of_the_pane() {
        assert_eq!(BubbleWidth::cap(800), 600);
        assert_eq!(BubbleWidth::cap(940), 705);
        assert_eq!(BubbleWidth::cap(0), 1);
    }

    #[test]
    fn conversation_end_is_the_last_visible_page() {
        assert!((adjustment_end(0.0, 1000.0, 200.0) - 800.0).abs() < f64::EPSILON);
        assert!(near_adjustment_end(790.0, 1000.0, 200.0, THREAD_END_SLACK));
        assert!(!near_adjustment_end(700.0, 1000.0, 200.0, THREAD_END_SLACK));
        assert!((adjustment_end(0.0, 150.0, 200.0) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn present_glide_eases_out_and_caps_duration() {
        assert!((present_offset(-400.0, 0.0) + 400.0).abs() < f64::EPSILON);
        assert!((present_offset(-400.0, 1.0)).abs() < f64::EPSILON);
        assert!(present_offset(-400.0, 0.5).abs() < 400.0 * 0.5);
        assert!((glide_duration(0.0) - MIN_GLIDE_MS).abs() < f64::EPSILON);
        assert!((glide_duration(1_000_000.0) - MAX_GLIDE_MS).abs() < f64::EPSILON);
        assert!((log_top_duration_ms(0.0) - 250.0).abs() < f64::EPSILON);
        assert!((log_top_duration_ms(1_000_000.0) - 800.0).abs() < f64::EPSILON);
        assert_eq!(PRESENT_MESSAGE_THRESHOLD, 25);
    }

    #[test]
    fn profile_meta_icons_are_filled_symbolic_paths() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/icons/hicolor/scalable/actions");
        for name in [
            "dn-building-2-symbolic.svg",
            "dn-map-pin-symbolic.svg",
            "dn-link-2-symbolic.svg",
            "dn-calendar-days-symbolic.svg",
            "dn-panel-bottom-open-symbolic.svg",
            "dn-mic-symbolic.svg",
            "dn-pin-symbolic.svg",
            "dn-archive-symbolic.svg",
            "dn-ban-symbolic.svg",
            "dn-volume-x-symbolic.svg",
            "dn-megaphone-symbolic.svg",
            "dn-smile-symbolic.svg",
            "dn-arrow-down-symbolic.svg",
            "dn-trash-2-symbolic.svg",
        ] {
            let svg = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(
                !svg.contains("fill=\"none\""),
                "{name} still has stroke-only Lucide markup"
            );
            assert!(
                svg.contains("fill=\"#2e3436\""),
                "{name} missing symbolic fill"
            );
        }
    }
}

#[cfg(test)]
mod embed_tests {
    use super::*;

    #[test]
    fn parses_youtube_aspect_ratios() {
        let wide = parse_aspect(Some("16 / 9")).unwrap();
        let tall = parse_aspect(Some("9 / 16")).unwrap();
        assert!((wide - 16.0 / 9.0).abs() < f32::EPSILON);
        assert!((tall - 9.0 / 16.0).abs() < f32::EPSILON);
        assert!(wide > 1.0);
        assert!(tall < 1.0);
    }

    #[test]
    fn synthesizes_youtube_embeds_from_watch_urls() {
        let embed = youtube_embed_from_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        assert_eq!(embed.kind.as_deref(), Some("video"));
        assert_eq!(
            embed.src.as_deref(),
            Some("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?autoplay=1")
        );
        assert_eq!(
            embed.poster.as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hq720.jpg")
        );
        assert_eq!(
            prefer_youtube_poster(Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"))
                .as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hq720.jpg")
        );
        assert_eq!(
            youtube_video_id("https://youtu.be/5X5csEbmHqs").as_deref(),
            Some("5X5csEbmHqs")
        );
        assert_eq!(
            youtube_video_id("https://www.youtube.com/shorts/abc123XYZ0_").as_deref(),
            Some("abc123XYZ0_")
        );
    }
}

#[cfg(test)]
mod readme_tests {
    use super::*;

    #[test]
    fn converts_html_images_to_markdown() {
        let md = htmlish_to_markdown("<p>Hi</p><img src=\"banner.png\" alt=\"banner\"><br/>More");
        assert!(md.contains("![banner](banner.png)"));
        assert!(md.contains("Hi"));
        assert!(md.contains("More"));
    }

    #[test]
    fn resolves_relative_github_images() {
        assert_eq!(
            github_asset_url("ada", "./banner.png"),
            "https://raw.githubusercontent.com/ada/ada/HEAD/banner.png"
        );
        assert_eq!(
            github_asset_url("ada", "https://example.com/a.png"),
            "https://example.com/a.png"
        );
    }

    #[test]
    fn splits_markdown_images_from_prose() {
        let parts = readme_parts("Hello\n\n![banner](./hi.png)\n\nBye", "ada");
        assert!(matches!(&parts[0], ReadmePart::Markdown(t) if t.contains("Hello")));
        assert!(
            matches!(&parts[1], ReadmePart::Image { url, alt } if url.contains("raw.githubusercontent.com/ada/ada/HEAD/hi.png") && alt == "banner")
        );
        assert!(matches!(&parts[2], ReadmePart::Markdown(t) if t.contains("Bye")));
    }
}

#[cfg(test)]
mod lightbox_tests {
    use super::*;

    #[test]
    fn lightbox_filename_keeps_a_safe_stem() {
        assert_eq!(lightbox_filename("01a-bc"), "01a-bc.webp");
        assert_eq!(lightbox_filename(""), "image.webp");
    }

    #[test]
    fn lightbox_index_matches_the_clicked_url() {
        let slides = [
            LightboxImage {
                id: "a".into(),
                url: "https://dev-null.sh/a.webp".into(),
                description: None,
            },
            LightboxImage {
                id: "b".into(),
                url: "https://dev-null.sh/b.webp".into(),
                description: Some("alt".into()),
            },
        ];
        assert_eq!(
            lightbox_index(&slides, Some("https://dev-null.sh/b.webp")),
            Some(1)
        );
        assert_eq!(lightbox_index(&slides, Some("/missing.webp")), None);
    }
}

#[cfg(test)]
mod suggestion_tests {
    use super::*;
    use devnull_api::CommitImage;

    fn user(username: &str, followed: bool) -> User {
        User {
            username: username.into(),
            is_followed: Some(followed),
            ..Default::default()
        }
    }

    #[test]
    fn first_commit_and_level_up_use_web_copy() {
        let first = Notification {
            kind: Some("first_commit".into()),
            ..Default::default()
        };
        assert_eq!(first.action(), "made their first commit");
        assert_eq!(
            notification_icon("first_commit"),
            "dn-git-commit-vertical-symbolic"
        );
        assert_eq!(notification_icon("leveled_up"), "dn-chevrons-up-symbolic");
        let notice = Notification {
            kind: Some("leveled_up".into()),
            level: Some(2),
            rank: Some("contributor".into()),
            ..Default::default()
        };
        assert_eq!(notice.level_up_title(), "You reached level 2: contributor.");
    }

    #[test]
    fn grouped_stars_keep_the_others_in_the_same_sentence() {
        assert_eq!(
            others_and_action(4, "starred your commit"),
            "and 4 others starred your commit"
        );
        assert_eq!(
            others_and_action(1, "starred your commit"),
            "and 1 other starred your commit"
        );
    }

    #[test]
    fn names_both_people_when_two_follow_or_star() {
        let alice = User {
            username: "alice".into(),
            name: Some("Alice".into()),
            ..User::default()
        };
        let bob = User {
            username: "bob".into(),
            name: Some("Bob".into()),
            ..User::default()
        };
        assert_eq!(
            notification_and_rest(&[&alice, &bob], 1, "followed you"),
            "and Bob followed you"
        );
        assert_eq!(
            notification_and_rest(&[&alice], 1, "starred your commit"),
            "and 1 other starred your commit"
        );
    }

    #[test]
    fn notification_thumb_uses_the_first_commit_image() {
        let item = Notification {
            kind: Some("mentioned".into()),
            commit: Some(Commit {
                images: vec![
                    CommitImage {
                        id: "first".into(),
                        url: Some("https://dev-null.sh/a.webp".into()),
                        ..Default::default()
                    },
                    CommitImage {
                        id: "second".into(),
                        url: Some("https://dev-null.sh/b.webp".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            notification_image_url(&item),
            Some("https://dev-null.sh/a.webp")
        );
        let follow = Notification {
            kind: Some("followed".into()),
            ..Default::default()
        };
        assert_eq!(notification_image_url(&follow), None);
    }

    #[test]
    fn notification_color_follows_the_newest_actor_not_the_commit_author() {
        let newest = User {
            id: "newest".into(),
            username: "newest".into(),
            lane: Some(Lane::Palette(5)),
            ..Default::default()
        };
        let earlier = User {
            id: "earlier".into(),
            username: "earlier".into(),
            lane: Some(Lane::Palette(2)),
            ..Default::default()
        };
        let author = User {
            id: "author".into(),
            username: "author".into(),
            lane: Some(Lane::Palette(1)),
            ..Default::default()
        };
        let starred = Notification {
            kind: Some("starred".into()),
            actor: Some(newest.clone()),
            actors: vec![newest.clone(), earlier],
            commit: Some(Commit {
                author: Some(author),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            notification_lane_user(&starred).and_then(|user| user.lane.clone()),
            Some(Lane::Palette(5))
        );
        let followed = Notification {
            kind: Some("followed".into()),
            actor: Some(newest),
            ..Default::default()
        };
        assert_eq!(
            notification_lane_user(&followed).and_then(|user| user.lane.clone()),
            Some(Lane::Palette(5))
        );
    }

    #[test]
    fn who_to_follow_skips_people_already_followed() {
        let users = [
            user("ada", true),
            user("grace", false),
            user("me", false),
            user("linus", false),
            user("dijkstra", false),
        ];
        let following = HashSet::from(["Linus".to_ascii_lowercase()]);
        let shown: Vec<&str> = suggestion_candidates(&users, Some("me"), &following)
            .iter()
            .map(|user| user.username.as_str())
            .collect();
        assert_eq!(shown, ["grace", "dijkstra"]);
    }

    #[test]
    fn who_to_follow_lands_after_the_fifth_commit() {
        assert_eq!(who_to_follow_index(0), None);
        assert_eq!(who_to_follow_index(3), Some(2));
        assert_eq!(who_to_follow_index(5), Some(4));
        assert_eq!(who_to_follow_index(20), Some(4));
    }

    #[test]
    fn preview_follow_label_matches_the_web() {
        assert_eq!(preview_follow_label(false, false), "Follow");
        assert_eq!(preview_follow_label(false, true), "Follow back");
        assert_eq!(preview_follow_label(true, true), "Following");
    }

    #[test]
    fn follows_you_chip_on_following_and_other_followers_lists() {
        assert!(shows_follows_you_chip(
            ConnectionsKind::Followers,
            false,
            true
        ));
        assert!(!shows_follows_you_chip(
            ConnectionsKind::Followers,
            true,
            true
        ));
        assert!(shows_follows_you_chip(
            ConnectionsKind::Following,
            false,
            true
        ));
        assert!(shows_follows_you_chip(
            ConnectionsKind::Following,
            true,
            true
        ));
        assert!(!shows_follows_you_chip(
            ConnectionsKind::Followers,
            false,
            false
        ));
        assert!(!shows_follows_you_chip(
            ConnectionsKind::Stargazers,
            false,
            true
        ));
        assert!(!shows_follows_you_chip(
            ConnectionsKind::PastelGivers,
            false,
            true
        ));
    }

    #[test]
    fn go_to_shortcuts_hide_remotes_when_they_are_off() {
        let with = go_to_shortcuts(true);
        let without = go_to_shortcuts(false);
        assert!(with
            .iter()
            .any(|(keys, label)| { *keys == ["g", "m"].as_slice() && *label == "Remotes" }));
        assert!(!without
            .iter()
            .any(|(keys, _)| *keys == ["g", "m"].as_slice()));
        assert!(without
            .iter()
            .any(|(keys, label)| *keys == ["g", "f"].as_slice() && *label == "Following"));
        assert!(without
            .iter()
            .any(|(keys, label)| *keys == ["g", "a"].as_slice() && *label == "Latest"));
    }

    #[test]
    fn timezone_city_uses_the_last_segment() {
        assert_eq!(timezone_city("America/New_York"), "New York");
        assert_eq!(timezone_city("UTC"), "UTC");
    }
}

#[cfg(test)]
mod skeleton_tests {
    use super::*;

    #[test]
    fn wash_is_lighter_in_light_mode() {
        let light = wash_rgb(false);
        let dark = wash_rgb(true);
        assert!(light.0 + light.1 + light.2 > dark.0 + dark.1 + dark.2);
    }
}

#[cfg(test)]
mod reply_rail_tests {
    use super::*;

    #[test]
    fn reply_split_sits_at_the_foot_of_the_post() {
        let height = 180.0;
        let y = reply_split_y(height);
        assert!(y > RAIL_NODE_Y);
        assert!(y < height);
        assert!(height - y <= RAIL_DOT_RING + 4.0);
    }

    #[test]
    fn first_level_replies_branch_off_the_original_post() {
        let first = nested_kind(
            CommitChrome {
                depth: 1,
                first: true,
                last: false,
                spine: false,
                ..CommitChrome::default()
            },
            "#d9480f",
        );
        let later = nested_kind(
            CommitChrome {
                depth: 1,
                first: false,
                last: true,
                spine: false,
                ..CommitChrome::default()
            },
            "#d9480f",
        );
        match (first, later) {
            (
                RailKind::Nested {
                    first: true,
                    continues: true,
                    spine: false,
                    depth: 1,
                    ..
                },
                RailKind::Nested {
                    first: false,
                    continues: false,
                    spine: false,
                    depth: 1,
                    ..
                },
            ) => {}
            other => panic!("first-level replies should elbow off the post, got {other:?}"),
        }
        assert_eq!(reply_spine_x(1), f64::from(RAIL_WIDTH) / 2.0);
    }

    #[test]
    fn root_replies_line_up_with_the_commit_text() {
        assert_eq!(reply_indent(1), 0);
        assert_eq!(reply_spine_x(1), f64::from(RAIL_WIDTH) / 2.0);
        assert_eq!(reply_avatar_left(1), f64::from(RAIL_WIDTH));
        assert!(reply_avatar_left(1) - REPLY_ELBOW_GAP > reply_spine_x(1));
    }

    #[test]
    fn nested_elbows_branch_off_the_parent_avatar() {
        assert_eq!(reply_indent(2), REPLY_INDENT);
        assert_eq!(
            reply_spine_x(2),
            f64::from(RAIL_WIDTH) + f64::from(REPLY_AVATAR) / 2.0
        );
        assert_eq!(reply_avatar_left(2), f64::from(RAIL_WIDTH + REPLY_INDENT));
        assert_eq!(
            reply_spine_x(2),
            reply_avatar_left(1) + f64::from(REPLY_AVATAR) / 2.0
        );
    }

    #[test]
    fn indentation_stops_at_three_levels() {
        assert_eq!(reply_indent(3), REPLY_INDENT * 2);
        assert_eq!(reply_indent(4), reply_indent(3));
        assert_eq!(reply_indent(8), reply_indent(3));
    }

    #[test]
    fn stub_posts_drop_a_dashed_tail_into_replies() {
        let chrome = CommitChrome {
            terminator: true,
            spine: true,
            ..CommitChrome::default()
        };
        match chrome.commit_kind(false) {
            RailKind::Commit {
                terminator,
                reply_tail,
                ..
            } => {
                assert!(terminator);
                assert!(reply_tail);
            }
            other => panic!("expected a commit rail, got {other:?}"),
        }
    }

    #[test]
    fn connected_posts_keep_a_solid_rail_through_replies() {
        let chrome = CommitChrome {
            connected: true,
            terminator: false,
            spine: true,
            ..CommitChrome::default()
        };
        match chrome.commit_kind(true) {
            RailKind::Commit {
                terminator,
                reply_tail,
                ..
            } => {
                assert!(!terminator);
                assert!(!reply_tail);
            }
            other => panic!("expected a commit rail, got {other:?}"),
        }
    }

    #[test]
    fn related_commits_end_on_their_own_dot() {
        let chrome = CommitChrome {
            connected: false,
            terminator: true,
            ..CommitChrome::default()
        };
        match chrome.commit_kind(true) {
            RailKind::Commit {
                incoming,
                terminator,
                ..
            } => {
                assert!(!incoming);
                assert!(terminator);
            }
            other => panic!("expected a commit rail, got {other:?}"),
        }
    }

    #[test]
    fn sibling_links_leave_a_gap_around_the_avatar() {
        const {
            assert!(REPLY_LINK_TOP < REPLY_NODE_Y);
            assert!(REPLY_LINK_RESUME > REPLY_NODE_Y);
        }
    }

    #[test]
    fn nested_rail_covers_the_avatar_column() {
        for depth in 1..=3 {
            let width = f64::from(reply_chrome_width(depth));
            let avatar_right = reply_avatar_left(depth) + f64::from(REPLY_AVATAR);
            assert!(reply_spine_x(depth) < width);
            assert!(avatar_right <= width);
            assert!(reply_avatar_left(depth) + f64::from(REPLY_AVATAR) / 2.0 < width);
        }
    }

    #[test]
    fn first_level_replies_preview_the_newest_three() {
        let mut replies: Vec<Commit> = (0..8)
            .map(|i| Commit {
                id: format!("r{i}"),
                created_at: DateTime::from_timestamp(i, 0),
                ..Commit::default()
            })
            .collect();
        sort_replies_newest_first(&mut replies);
        let shown = visible_replies(&replies, false, 0);
        assert_eq!(
            shown
                .iter()
                .map(|commit| commit.id.as_str())
                .collect::<Vec<_>>(),
            ["r7", "r6", "r5"]
        );
        assert_eq!(visible_replies(&replies, true, 0).len(), 8);
        assert!(visible_replies(&replies, false, 1).is_empty());
        assert_eq!(visible_replies(&replies, true, 1).len(), 8);
        assert_eq!(visible_replies(&replies[..2], false, 0).len(), 2);
    }
}

#[cfg(test)]
mod hover_tests {
    use super::*;

    #[test]
    fn dimming_leaves_the_hovered_thread_lit() {
        assert!(hover_row_lit(None, Some("root"), Some("alice"), "root"));
        assert!(!hover_row_lit(None, Some("root"), Some("bob"), "other"));
    }

    #[test]
    fn expanded_replies_stay_lit_with_their_parent() {
        assert!(hover_row_lit(None, Some("root"), Some("bob"), "root"));
    }

    #[test]
    fn author_hover_outranks_commit_hover() {
        assert!(hover_row_lit(
            Some("alice"),
            Some("root"),
            Some("alice"),
            "other"
        ));
        assert!(!hover_row_lit(
            Some("alice"),
            Some("root"),
            Some("bob"),
            "root"
        ));
    }

    #[test]
    fn nothing_is_lit_when_the_pointer_is_away() {
        assert!(!hover_row_lit(None, None, Some("alice"), "root"));
    }
}
