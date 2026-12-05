//! CatTube: a native Linux YouTube app for TV screens and remotes.
//!
//! One full-screen window, driven with arrows, OK (Enter) and Back (Esc).
//! The screens' logic lives in `cattube_core::tube`; this file runs the
//! window, the background jobs (YouTube requests, pictures, sign-in, the
//! yt-dlp updates) and the player.

mod canvas;
mod i18n;
mod icons;
mod images;
mod jobs;
mod keys;
mod motion;
mod pointer;
mod prefs;
mod remote;
mod target;
mod theme;
mod ui;
mod widgets;
mod yt;

use canvas::Canvas;
use cattube_core::account::{self, Accounts};
use cattube_core::input::{Action, InputMapper};
use cattube_core::player::{self, Codec, PlayOptions, RESOLUTIONS, SPEEDS};
use cattube_core::scan::Scan;
use cattube_core::tube::{Ctx, Effect, Screen, Section, SettingRow, Tube};
use cattube_core::youtube::{self as ytc, Details, Page, Tile};
use eframe::egui;
use jobs::Jobs;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use target::Target;

enum Msg {
    Page(u64, String, Result<Page, String>),
    More(u64, String, String, Result<Page, String>),
    Search(u64, String, Result<Page, String>),
    SearchMore(u64, Result<Page, String>),
    Suggestions(String, Vec<String>),
    Details(String, Result<Details, String>),
    Votes(String, Option<(u64, u64)>),
    SignInCode(Result<(String, String), String>),
    TvCode(Result<String, String>),
    SignedIn(Result<(String, String, u64), String>),
    AccountName(String, Option<(String, String)>),
    Done(String),
    /// A background job with nothing to show.
    Quiet,
    Image(String, Option<String>),
    Tools(Result<String, String>),
    /// A player ended: its number (see `App::player_seq`) and what it saw.
    PlaybackDone(u64, yt::Ended),
    /// That player's current video was hidden behind the browser.
    PlayerHidden(u64, Tile),
    PlayerChanged(u64, Tile),
}

struct App {
    tube: Tube,
    accounts: Accounts,
    prefs: prefs::Prefs,
    config: PathBuf,
    cache: PathBuf,
    data: PathBuf,
    jobs: Jobs<Msg>,
    mapper: InputMapper,
    pointer: pointer::Pointer,
    /// Where the pointer was last seen.
    pointer_at: Option<egui::Pos2>,
    /// Fading out before handing the screen back to CatosTV.
    closing: Option<Instant>,
    hits: Vec<(egui::Rect, Target)>,
    images: images::Images,
    pictures: HashMap<String, Option<String>>,
    wanted: RefCell<Vec<String>>,
    fetching: HashSet<String>,
    toast: Option<(String, Instant)>,
    /// Bumped to stop waiting for a sign-in code.
    sign_in_wait: Arc<AtomicU64>,
    player: Option<yt::PlayerProcess>,
    /// Counts the players started; only the newest one's end counts.
    player_seq: u64,
    /// The current video, retained while browsing and returning to playback.
    now_playing: Option<Tile>,
    positions: Vec<(String, f64)>,
    votes: HashMap<String, (u64, u64)>,
    tools: Scan<String>,
    /// Started with `--play`: close when the video ends.
    quit_after_play: bool,
    /// When the phone code on screen was asked for (a new one every 4 min).
    tv_code_at: Option<Instant>,
    was_focused: bool,
    search_generation: u64,
    search_query: String,
    account_generation: u64,
    page_requests: HashSet<(String, String)>,
    home_prefetches: u8,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, start: Start) -> Self {
        theme::setup(&cc.egui_ctx);
        let config = cattube_core::env::config_dir();
        let cache = cattube_core::env::cache_dir();
        let data = player::data_home();
        let prefs = prefs::load(&config);
        theme::set_accent(&prefs.accent);
        i18n::set_language(prefs.language);
        let accounts = account::load(&config);
        let positions = player::load_positions(&data);
        let ctx = Ctx {
            signed_in: accounts.active().is_some(),
            accounts: accounts.list.len(),
            sponsorblock: prefs.sponsorblock,
            playing: false,
        };
        let (mut tube, mut effects) = Tube::open(ctx);
        tube.recent = std::fs::read_to_string(data.join("searches.txt"))
            .map(|t| {
                t.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(cattube_core::tube::RECENT_SEARCHES)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut app = App {
            tube: tube.clone(),
            accounts,
            prefs,
            config,
            cache,
            data: data.clone(),
            jobs: Jobs::new(&cc.egui_ctx),
            mapper: InputMapper::new(),
            pointer: pointer::Pointer::new(),
            pointer_at: None,
            closing: None,
            hits: Vec::new(),
            images: images::Images::new(),
            pictures: HashMap::new(),
            wanted: RefCell::new(Vec::new()),
            fetching: HashSet::new(),
            toast: None,
            sign_in_wait: Arc::new(AtomicU64::new(0)),
            player: None,
            player_seq: 0,
            now_playing: None,
            positions,
            votes: HashMap::new(),
            tools: Scan::Busy,
            quit_after_play: false,
            was_focused: true,
            search_generation: 0,
            search_query: String::new(),
            tv_code_at: None,
            account_generation: 0,
            page_requests: HashSet::new(),
            home_prefetches: 0,
        };
        app.jobs.spawn(move || Msg::Tools(yt::ensure_tools(&data)));
        match start {
            Start::Play(id, title) => {
                app.quit_after_play = true;
                effects.clear();
                let tile = Tile {
                    id: id.clone(),
                    title,
                    ..Tile::default()
                };
                app.play(&cc.egui_ctx, tile, false, Vec::new());
            }
            Start::Section(s) => {
                tube.header = true;
                tube.header_index = Section::ALL.iter().position(|x| *x == s).unwrap_or(0);
                effects.extend(tube.handle(Action::Ok, ctx, &|_| false));
            }
            Start::Home => {}
        }
        app.tube = tube;
        for e in effects {
            app.effect(&cc.egui_ctx, e);
        }
        app
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            signed_in: self.accounts.active().is_some(),
            accounts: self.accounts.list.len(),
            sponsorblock: self.prefs.sponsorblock,
            playing: self.now_playing.is_some() && self.player.is_some(),
        }
    }

    fn yt_ctx(&self) -> String {
        ytc::context(self.prefs.language.key(), &self.prefs.region)
    }

    fn refresh(&self) -> Option<String> {
        self.accounts.active().map(|a| a.refresh_token.clone())
    }

    fn toast(&mut self, ctx: &egui::Context, text: &str) {
        self.toast = Some((text.to_string(), Instant::now() + Duration::from_secs(3)));
        ctx.request_repaint();
    }

    fn save_accounts(&mut self, ctx: &egui::Context) {
        if let Err(e) = account::save(&self.config, &self.accounts) {
            self.toast(ctx, &format!("Could not save the account ({e})"));
        }
    }

    fn save_prefs(&mut self, ctx: &egui::Context) {
        if let Err(e) = prefs::save(&self.config, &self.prefs) {
            self.toast(ctx, &format!("Could not save the settings ({e})"));
        }
    }

    fn resume_at(&self, id: &str) -> Option<f64> {
        self.positions
            .iter()
            .find(|(x, _)| x == id)
            .map(|(_, s)| *s)
    }

    fn effect(&mut self, ctx: &egui::Context, e: Effect) {
        let yctx = self.yt_ctx();
        let refresh = self.refresh();
        let generation = self.account_generation;
        match e {
            // History is what was watched here.
            Effect::Load(id) if id == ytc::feeds::HISTORY => {
                self.positions = player::load_positions(&self.data);
                let mut list = self.watched();
                for tile in &mut list {
                    if let Some(point) = player::checkpoint(&self.data, &tile.id) {
                        tile.progress = if point.finished {
                            Some(1.0)
                        } else {
                            point
                                .duration
                                .map(|d| (point.position / d).clamp(0.0, 1.0) as f32)
                        };
                        tile.meta = if point.finished {
                            "Watched".into()
                        } else {
                            format!("Resume at {}", player::position_clock(point.position))
                        };
                        if tile.badge.is_empty()
                            && let Some(d) = point.duration
                        {
                            tile.badge = player::position_clock(d);
                        }
                    }
                }
                self.tube
                    .replace_page(&id, Ok(cattube_core::watched::page(&list)));
            }
            Effect::Load(id) if id == ytc::feeds::SUBSCRIPTIONS && refresh.is_some() => {
                if !self.page_requests.insert((id.clone(), String::new())) {
                    return;
                }
                self.jobs.spawn(move || {
                    let r = yt::subscriptions(&yctx, refresh.as_deref());
                    Msg::Page(generation, id, r)
                })
            }
            Effect::Load(id) => {
                if !self.page_requests.insert((id.clone(), String::new())) {
                    return;
                }
                if id == ytc::feeds::HOME {
                    self.home_prefetches = 0;
                }
                self.jobs.spawn(move || {
                    let mut r = yt::page(&yctx, &id, refresh.as_deref());
                    if id == ytc::feeds::HOME
                        && let Ok(p) = r.as_mut()
                    {
                        ytc::tidy_home(p);
                    }
                    Msg::Page(generation, id, r)
                })
            }
            Effect::LoadMore { browse_id, token } => {
                if !self
                    .page_requests
                    .insert((browse_id.clone(), token.clone()))
                {
                    return;
                }
                self.jobs.spawn(move || {
                    let mut r = yt::more(&yctx, &token, refresh.as_deref());
                    if browse_id == ytc::feeds::HOME
                        && let Ok(p) = r.as_mut()
                    {
                        ytc::tidy_home(p);
                    }
                    Msg::More(generation, browse_id, token, r)
                })
            }
            Effect::Search(q) => {
                // Kept on this TV for next time (Search shows them first).
                self.tube.remember_search(&q);
                let list: String = self
                    .tube
                    .recent
                    .iter()
                    .map(|r| r.chars().filter(|c| !c.is_control()).collect::<String>() + "\n")
                    .collect();
                let _ = std::fs::create_dir_all(&self.data);
                let _ = std::fs::write(self.data.join("searches.txt"), list);
                self.search_generation += 1;
                self.search_query = q.clone();
                let generation = self.search_generation;
                self.jobs.spawn(move || {
                    let result = yt::search(&yctx, &q, refresh.as_deref());
                    Msg::Search(generation, q, result)
                })
            }
            Effect::SearchMore(t) => {
                let generation = self.search_generation;
                self.jobs.spawn(move || {
                    Msg::SearchMore(generation, yt::search_more(&yctx, &t, refresh.as_deref()))
                })
            }
            Effect::Suggest(q) => self.jobs.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                let s = yt::suggestions(&q);
                Msg::Suggestions(q, s)
            }),
            Effect::Details(id) => {
                let id2 = id.clone();
                self.jobs
                    .spawn(move || Msg::Votes(id2.clone(), yt::votes(&id2)));
                self.jobs.spawn(move || {
                    let r = yt::details(&yctx, &id, refresh.as_deref());
                    Msg::Details(id, r)
                })
            }
            Effect::Play { tile, from_start } => {
                // The rest of the row it came from plays after it.
                let queue = self.queue_after(&tile);
                self.play(ctx, *tile, from_start, queue);
            }
            Effect::SignInStart => {
                let generation = self.sign_in_wait.fetch_add(1, Ordering::SeqCst) + 1;
                let wait = self.sign_in_wait.clone();
                let device = self.accounts.device_id.clone();
                let (tx, rctx) = self.jobs.sender();
                std::thread::spawn(move || {
                    let send = |m: Msg| {
                        let _ = tx.send(m);
                        rctx.request_repaint();
                    };
                    let code = match yt::sign_in_code(&device) {
                        Ok(c) => c,
                        Err(e) => return send(Msg::SignInCode(Err(e))),
                    };
                    let url = code
                        .url
                        .trim_start_matches("https://")
                        .trim_start_matches("www.")
                        .to_string();
                    send(Msg::SignInCode(Ok((code.user_code.clone(), url))));
                    let keep = || wait.load(Ordering::SeqCst) == generation;
                    let r = yt::sign_in_wait(&code, &keep);
                    if keep() {
                        send(Msg::SignedIn(r));
                    }
                });
            }
            Effect::TvCode => {
                self.tv_code_at = Some(Instant::now());
                let config = cattube_core::env::config_dir();
                self.jobs.spawn(move || {
                    // The service the phone talks to (CatosTV runs it already).
                    remote::ensure_running();
                    Msg::TvCode(remote::tv_code(&config))
                });
            }
            Effect::SignInStop => {
                self.sign_in_wait.fetch_add(1, Ordering::SeqCst);
            }
            Effect::SwitchAccount(i) => {
                if i < self.accounts.list.len() {
                    self.accounts.active = i;
                    self.reset_requests();
                    self.save_accounts(ctx);
                    let c = self.ctx();
                    for e in self.tube.reset(c) {
                        self.effect(ctx, e);
                    }
                }
            }
            Effect::SignOut(i) => {
                // Cancelled at Google as well, in the background.
                if let Some(refresh) = self.accounts.list.get(i).map(|a| a.refresh_token.clone()) {
                    self.jobs.spawn(move || {
                        if !yt::revoke(&refresh) {
                            eprintln!("cattube: Google did not confirm the sign-out");
                        }
                        Msg::Quiet
                    });
                }
                self.accounts.remove(i);
                self.reset_requests();
                self.save_accounts(ctx);
                self.toast(ctx, "Signed out");
                let c = self.ctx();
                for e in self.tube.reset(c) {
                    self.effect(ctx, e);
                }
            }
            Effect::Rate(id, r) => {
                if let Some(rt) = refresh {
                    self.jobs.spawn(move || {
                        Msg::Done(match yt::rate(&yctx, &id, r, &rt) {
                            Ok(()) => match r {
                                ytc::Rating::Like => "Liked".into(),
                                ytc::Rating::Dislike => "Disliked".into(),
                                ytc::Rating::None => "Rating removed".into(),
                            },
                            Err(e) => e,
                        })
                    });
                }
            }
            Effect::Subscribe { channel_id, on } => {
                if let Some(rt) = refresh {
                    self.jobs.spawn(move || {
                        Msg::Done(match yt::subscribe(&yctx, &channel_id, on, &rt) {
                            Ok(()) if on => "Subscribed".into(),
                            Ok(()) => "Unsubscribed".into(),
                            Err(e) => e,
                        })
                    });
                }
            }
            Effect::WatchLater(id) => {
                if let Some(rt) = refresh {
                    self.jobs.spawn(move || {
                        Msg::Done(match yt::watch_later(&yctx, &id, &rt) {
                            Ok(()) => "Saved to Watch later".into(),
                            Err(e) => e,
                        })
                    });
                }
            }
            Effect::Setting(row, d) => self.setting(ctx, row, d),
            Effect::Close => {
                // On CatosTV the window fades to dark first; the TV's own
                // screen then fades in from dark, so nothing flashes between.
                if std::env::var_os("CATOSTV_APP_ID").is_some() && self.closing.is_none() {
                    self.closing = Some(Instant::now());
                    ctx.request_repaint();
                    return;
                }
                if hand_back_screen() {
                    // The window is behind the TV's own screen now, where it
                    // draws nothing and so would never act on a close
                    // request: end here (the player goes with it).
                    if let Some(p) = self.player.take() {
                        yt::checkpoint_player(&self.data, &p);
                        p.stop();
                    }
                    std::process::exit(0);
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close)
            }
            Effect::Toast(t) => self.toast(ctx, &t),
            Effect::ShowPlayer => {
                if yt::raise_window(yt::PLAYER_WINDOW) {
                    self.tube.now_playing = false;
                } else {
                    self.toast(ctx, "Could not go back to the video");
                }
            }
        }
    }

    /// The tiles after `tile` in the row it was picked from (a playlist
    /// plays on in order).
    fn queue_after(&self, tile: &Tile) -> Vec<Tile> {
        let page = match self.tube.screen() {
            Some(Screen::Page { page, .. }) => page.items().first().cloned(),
            Some(Screen::Search { results, .. }) => results.items().first().cloned(),
            _ => self.tube.current().and_then(|p| p.items().first().cloned()),
        };
        let Some(p) = page else { return Vec::new() };
        // Only a playlist plays on by itself; other rows leave it to
        // YouTube's own "up next".
        let playlist = matches!(self.tube.screen(), Some(Screen::Page { browse_id, .. }) if browse_id.starts_with("VL"));
        if !playlist {
            return Vec::new();
        }
        p.shelves
            .iter()
            .find(|s| s.tiles.iter().any(|t| t.id == tile.id))
            .map(|s| {
                s.tiles
                    .iter()
                    .skip_while(|t| t.id != tile.id)
                    .skip(1)
                    .filter(|t| t.playable())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn setting(&mut self, ctx: &egui::Context, row: SettingRow, d: i32) {
        match row {
            SettingRow::Quality => {
                self.prefs.max_height = prefs::cycle(&RESOLUTIONS, self.prefs.max_height, -d)
            }
            SettingRow::Codec => self.prefs.codec = prefs::cycle(&Codec::ALL, self.prefs.codec, d),
            SettingRow::Hdr => self.prefs.hdr = !self.prefs.hdr,
            SettingRow::Speed => self.prefs.speed = prefs::cycle(&SPEEDS, self.prefs.speed, d),
            SettingRow::Subtitles => self.prefs.subs_on = !self.prefs.subs_on,
            SettingRow::Buffer => {
                self.prefs.buffer = prefs::cycle(&player::BUFFERS, self.prefs.buffer, d)
            }
            SettingRow::SubtitleLanguage => {
                let languages = ["en", "ar", "de", "fr", "es", "hi"];
                let cur = languages
                    .iter()
                    .copied()
                    .find(|v| *v == self.prefs.sub_lang)
                    .unwrap_or("en");
                self.prefs.sub_lang = prefs::cycle(&languages, cur, d).to_string();
            }
            SettingRow::Language | SettingRow::Region => {
                if row == SettingRow::Language {
                    self.prefs.language =
                        prefs::cycle(&i18n::Language::ALL, self.prefs.language, d);
                    i18n::set_language(self.prefs.language);
                } else {
                    let cur = player::REGIONS
                        .iter()
                        .copied()
                        .find(|r| *r == self.prefs.region)
                        .unwrap_or("US");
                    self.prefs.region = prefs::cycle(&player::REGIONS, cur, d).to_string();
                }
                self.reset_requests();
                // The lists are for the old country: load them again, but
                // stay on this row.
                let at = match self.tube.screen() {
                    Some(Screen::Settings { index, .. }) => *index,
                    _ => 0,
                };
                let c = self.ctx();
                let effects = self.tube.reset(c);
                self.tube.stack.push(Screen::Settings {
                    index: at,
                    groups: false,
                });
                for e in effects {
                    self.effect(ctx, e);
                }
            }
            SettingRow::Autoplay => {
                self.prefs.autoplay = prefs::cycle(&prefs::Autoplay::ALL, self.prefs.autoplay, d)
            }
            SettingRow::SponsorBlock => self.prefs.sponsorblock = !self.prefs.sponsorblock,
            SettingRow::Category(i) => {
                let key = cattube_core::community::CATEGORIES[i].0.to_string();
                if self.prefs.skips(&key) {
                    self.prefs.sb_categories.retain(|c| *c != key);
                } else {
                    self.prefs.sb_categories.push(key);
                }
            }
            // Opens its own screen (the tube handles it).
            SettingRow::LinkPhone => {}
            SettingRow::UpdateYtDlp => {
                self.tools = Scan::Busy;
                let data = self.data.clone();
                self.jobs.spawn(move || Msg::Tools(yt::update_tools(&data)));
                return;
            }
            SettingRow::Account(_) | SettingRow::AddAccount => return,
        }
        self.save_prefs(ctx);
    }

    fn watched(&self) -> Vec<Tile> {
        std::fs::read_to_string(self.data.join("watched.conf"))
            .map(|t| cattube_core::watched::parse(&t))
            .unwrap_or_default()
    }

    fn play(&mut self, ctx: &egui::Context, tile: Tile, from_start: bool, queue: Vec<Tile>) {
        if !from_start
            && self.player.is_some()
            && self
                .now_playing
                .as_ref()
                .is_some_and(|active| active.id == tile.id)
        {
            self.effect(ctx, Effect::ShowPlayer);
            return;
        }
        self.positions = player::load_positions(&self.data);
        if let Some(old) = self.player.take() {
            yt::checkpoint_player(&self.data, &old);
            old.stop();
        }
        let (r, g, b) = theme::accent_rgb();
        let start = if from_start {
            0.0
        } else {
            self.resume_at(&tile.id).unwrap_or(0.0)
        };
        let o = PlayOptions {
            video_id: tile.id.clone(),
            title: tile.title.clone(),
            start,
            speed: self.prefs.speed,
            max_height: self.prefs.max_height,
            codec: self.prefs.codec,
            hdr: self.prefs.hdr,
            sub_langs: self.prefs.sub_lang.clone(),
            subs_on: self.prefs.subs_on,
            accent: format!("{r:02x}{g:02x}{b:02x}"),
            buffer_mib: self.prefs.buffer,
            hide_on_back: on_catostv() && !self.quit_after_play,
        };
        if !player::yt_dlp_path(&self.data).is_file() {
            return self.toast(ctx, "Getting the player ready, try again in a moment");
        }
        match yt::start_player(&o, &self.data) {
            Ok(child) => {
                self.player = Some(child.clone());
                self.player_seq += 1;
                let seq = self.player_seq;
                self.now_playing = None;
                self.tube.now_playing = false;
                let (tx, rctx) = self.jobs.sender();
                let (htx, hctx) = self.jobs.sender();
                let (vtx, vctx) = self.jobs.sender();
                let s = yt::Session {
                    ctx: self.yt_ctx(),
                    refresh: self.refresh(),
                    cache: self.cache.clone(),
                    autoplay: self.prefs.autoplay,
                    sponsorblock: self
                        .prefs
                        .sponsorblock
                        .then(|| self.prefs.sb_categories.clone()),
                    codec: self.prefs.codec,
                    hdr: self.prefs.hdr,
                    region: self.prefs.region.clone(),
                    start,
                    queue,
                    on_video: Some(Box::new(move |tile| {
                        let _ = vtx.send(Msg::PlayerChanged(seq, tile));
                        vctx.request_repaint();
                    })),
                    on_hide: Some(Box::new(move |title| {
                        let _ = htx.send(Msg::PlayerHidden(seq, title));
                        hctx.request_repaint();
                    })),
                };
                let (data, quit) = (self.data.clone(), self.quit_after_play);
                yt::spawn_watcher(child, tile, s, move |ended| {
                    // Where it stopped is saved right here: CatTube's window
                    // may be hidden (behind the TV's own screen), and a hidden
                    // window handles nothing until it shows again.
                    save_positions(&data, &ended.positions);
                    let show_error = ended.error.is_some();
                    if !quit || show_error {
                        let _ = tx.send(Msg::PlaybackDone(seq, ended));
                        rctx.request_repaint();
                    }
                    if quit {
                        if show_error {
                            // Give the viewer time to read the playback error.
                            std::thread::sleep(Duration::from_secs(3));
                        }
                        let _ = hand_back_screen();
                        std::process::exit(0);
                    }
                });
            }
            Err(e) => self.toast(ctx, &e),
        }
    }

    fn message(&mut self, ctx: &egui::Context, msg: Msg) {
        let c = self.ctx();
        match msg {
            Msg::Page(generation, id, r) => {
                if generation == self.account_generation {
                    self.page_requests.remove(&(id.clone(), String::new()));
                    self.tube.replace_page(&id, r);
                    if id == ytc::feeds::HOME {
                        self.prefetch_home(ctx);
                    }
                }
            }
            Msg::More(generation, id, tok, r) => {
                if generation == self.account_generation {
                    self.page_requests.remove(&(id.clone(), tok.clone()));
                    match r {
                        Ok(p) => {
                            self.tube.on_more(&id, &tok, p);
                            if id == ytc::feeds::HOME {
                                self.prefetch_home(ctx);
                            }
                        }
                        Err(e) => self.toast(ctx, &e),
                    }
                }
            }
            Msg::Search(generation, query, r) => {
                if search_matches(&self.tube, self.search_generation, generation, &query) {
                    self.tube.on_search(r);
                }
            }
            Msg::SearchMore(generation, r) => {
                if search_matches(
                    &self.tube,
                    self.search_generation,
                    generation,
                    &self.search_query,
                ) {
                    self.tube.on_search_more(r);
                }
            }
            Msg::Suggestions(q, s) => self.tube.on_suggestions(&q, s),
            Msg::Details(id, r) => self.tube.on_details(&id, r),
            Msg::Votes(id, v) => {
                if let Some(v) = v {
                    self.votes.insert(id, v);
                }
            }
            Msg::SignInCode(r) => self.tube.on_sign_in_code(r),
            Msg::TvCode(r) => self.tube.on_tv_code(r),
            Msg::SignedIn(r) => match r {
                Ok((refresh, access, expires_at)) => {
                    yt::remember_token(&refresh, &access, expires_at);
                    self.accounts.add(account::Account {
                        name: "YouTube account".into(),
                        refresh_token: refresh.clone(),
                        ..account::Account::default()
                    });
                    self.reset_requests();
                    self.save_accounts(ctx);
                    self.toast(ctx, "Signed in");
                    let yctx = self.yt_ctx();
                    self.jobs.spawn(move || {
                        let n = yt::account_name(&yctx, &refresh);
                        Msg::AccountName(refresh, n)
                    });
                    let c = self.ctx();
                    for e in self.tube.on_signed_in(Ok(()), c) {
                        self.effect(ctx, e);
                    }
                }
                Err(e) => {
                    for e in self.tube.on_signed_in(Err(e), c) {
                        self.effect(ctx, e);
                    }
                }
            },
            Msg::AccountName(refresh, n) => {
                if let Some((name, photo)) = n
                    && let Some(a) = self
                        .accounts
                        .list
                        .iter_mut()
                        .find(|a| a.refresh_token == refresh)
                {
                    a.name = name;
                    a.photo = photo;
                    self.save_accounts(ctx);
                }
            }
            Msg::Done(t) => self.toast(ctx, &t),
            Msg::Quiet => {}
            Msg::Image(url, path) => {
                self.fetching.remove(&url);
                self.pictures.insert(url, path);
            }
            Msg::Tools(r) => {
                self.tools = match r {
                    Ok(v) => Scan::Done(vec![v]),
                    Err(e) => {
                        self.toast(ctx, &e);
                        Scan::Failed(e)
                    }
                };
            }
            Msg::PlayerChanged(seq, tile) => {
                if seq == self.player_seq && self.player.is_some() {
                    self.now_playing = Some(tile);
                    if self.tube.section == Section::History && keys::window_focused(ctx) {
                        self.effect(ctx, Effect::Load(ytc::feeds::HISTORY.to_string()));
                    }
                }
            }
            Msg::PlayerHidden(seq, tile) => {
                if seq == self.player_seq && self.player.is_some() {
                    self.positions = player::load_positions(&self.data);
                    self.now_playing = Some(tile);
                    // Focus on the bar: OK goes straight back.
                    self.tube.now_playing = true;
                    self.tube.header = false;
                    if self.tube.section == Section::History {
                        self.effect(ctx, Effect::Load(ytc::feeds::HISTORY.to_string()));
                    }
                }
            }
            Msg::PlaybackDone(seq, ended) => {
                // An older player (replaced by a newer one): only where it
                // stopped counts. Its end must not bring CatTube over the
                // video playing now, or wait for that one to end.
                let current = seq == self.player_seq;
                if current {
                    self.player = None;
                    self.now_playing = None;
                    self.tube.now_playing = false;
                }
                // Saved already when it ended (save_positions): read back.
                self.positions = player::load_positions(&self.data);
                // The speed picked in the player is kept for the next video.
                if let Some(sp) = ended.speed
                    && SPEEDS.iter().any(|x| (x - sp).abs() < 1e-6)
                    && (sp - self.prefs.speed).abs() > 1e-6
                {
                    self.prefs.speed = sp;
                    self.save_prefs(ctx);
                }
                if !current {
                    return;
                }
                if let Some(message) = ended.error {
                    self.toast(ctx, message);
                    if self.quit_after_play {
                        return;
                    }
                }
                if self.quit_after_play {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                // Fresh progress must not steal focus from another window.
                if matches!(
                    self.tube.section,
                    Section::History | Section::Home | Section::Subscriptions
                ) && let Some(id) = self.tube.section.browse_id()
                {
                    self.effect(ctx, Effect::Load(id.to_string()));
                }
            }
        }
    }

    fn reset_requests(&mut self) {
        self.account_generation += 1;
        self.search_generation += 1;
        self.page_requests.clear();
        self.home_prefetches = 0;
    }

    /// Show the first recommendations immediately, then fill out a short
    /// Home page without making the user wait at its last row.
    fn prefetch_home(&mut self, ctx: &egui::Context) {
        if self.accounts.active().is_none() || self.home_prefetches >= 2 {
            return;
        }
        let Some(page) = self
            .tube
            .pages
            .get(ytc::feeds::HOME)
            .and_then(|p| p.items().first())
        else {
            return;
        };
        if page.shelves.len() >= 8 && page.tiles().len() >= 48 {
            return;
        }
        if let Some(token) = page.continuation.clone() {
            self.home_prefetches += 1;
            self.effect(
                ctx,
                Effect::LoadMore {
                    browse_id: ytc::feeds::HOME.into(),
                    token,
                },
            );
        }
    }

    fn fetch_pictures(&mut self) {
        let wanted = std::mem::take(&mut *self.wanted.borrow_mut());
        for url in wanted {
            if self.pictures.contains_key(&url)
                || self.fetching.contains(&url)
                || self.fetching.len() >= 8
            {
                continue;
            }
            self.fetching.insert(url.clone());
            let cache = self.cache.clone();
            self.jobs.spawn(move || {
                let path = yt::fetch_image(&cache, &url);
                Msg::Image(url, path)
            });
        }
    }

    fn loading(&self) -> bool {
        matches!(self.tube.current(), Some(Scan::Busy))
            || matches!(self.tools, Scan::Busy)
            || matches!(
                self.tube.screen(),
                Some(
                    Screen::Page {
                        page: Scan::Busy,
                        ..
                    } | Screen::Search {
                        results: Scan::Busy,
                        ..
                    } | Screen::SignIn { .. }
                        | Screen::Menu {
                            details: Scan::Busy,
                            ..
                        }
                )
            )
    }
}

fn search_matches(tube: &Tube, current: u64, received: u64, query: &str) -> bool {
    current == received
        && matches!(tube.screen(), Some(Screen::Search { osk, .. }) if osk.text().trim() == query.trim())
}

fn hit_test(hits: &[(egui::Rect, Target)], pos: egui::Pos2) -> Option<Target> {
    hits.iter()
        .rev()
        .find(|(r, _)| r.contains(pos))
        .map(|(_, t)| *t)
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(Screen::Search { osk, .. }) = self.tube.stack.last_mut() {
            osk.configure_arabic(self.prefs.language == i18n::Language::Arabic);
        }
        for msg in self.jobs.drain() {
            self.message(ctx, msg);
        }
        if let Some(Screen::TvCode { code }) = self.tube.screen() {
            let stale = self
                .tv_code_at
                .is_none_or(|t| t.elapsed() > Duration::from_secs(240));
            if stale && !matches!(code, Scan::Busy) {
                self.effect(ctx, Effect::TvCode);
            }
            ctx.request_repaint_after(Duration::from_secs(5));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let focused = keys::window_focused(&ctx);
        if !focused && self.was_focused {
            self.mapper.reset();
        }
        self.was_focused = focused;
        let events = keys::collect(&ctx);
        let mut actions = self
            .mapper
            .map(&events, keys::now(&ctx), self.tube.text_mode());
        let mut p = self.pointer.collect(&ctx);
        if self.closing.is_some() {
            actions.clear();
            p = Default::default();
        }
        let c = self.ctx();
        let positions = self.positions.clone();
        let resumable = move |id: &str| positions.iter().any(|(x, _)| x == id);
        let mut effects = Vec::new();
        for action in actions {
            effects.extend(self.tube.handle(action, c, &resumable));
        }
        // The pointer focuses what it is over; a click is OK on it.
        let point = |tube: &mut Tube, t: Option<Target>| match t {
            Some(Target::Tube(r, col)) => {
                tube.now_playing = false;
                ui::tube::focus(tube, r, col)
            }
            Some(t @ (Target::Key(..) | Target::Suggestion(_))) => {
                tube.now_playing = false;
                ui::tube::focus_search(tube, t)
            }
            Some(Target::NowPlaying) => {
                tube.header = false;
                tube.now_playing = true;
                true
            }
            _ => false,
        };
        // Only a pointer that really moves picks things: the window opening
        // under a resting pointer reports a move too.
        if let Some(pos) = p.moved_to {
            let moved = self
                .pointer_at
                .map_or(ctx.input(|i| i.time) > 1.5, |at| (at - pos).length() > 2.0);
            self.pointer_at = Some(pos);
            if moved {
                point(&mut self.tube, hit_test(&self.hits, pos));
            }
        }
        if let Some(pos) = p.click
            && point(&mut self.tube, hit_test(&self.hits, pos))
        {
            effects.extend(self.tube.handle(Action::Ok, c, &resumable));
        }
        if p.back {
            effects.extend(self.tube.handle(Action::Back, c, &resumable));
        }
        let (n, action) = if p.wheel > 0 {
            (p.wheel, Action::Up)
        } else {
            (-p.wheel, Action::Down)
        };
        for _ in 0..n.min(5) {
            effects.extend(self.tube.handle(action, c, &resumable));
        }
        for e in effects {
            self.effect(&ctx, e);
        }
        if self.mapper.needs_tick() {
            ctx.request_repaint();
        }

        let canvas: Canvas<Target> = Canvas::new(ui, 0);
        let now = keys::now(&ctx);
        canvas.background_at(None, false, now);
        let pics = ui::tube::Pics {
            images: &self.images,
            cache: &self.pictures,
            wanted: &self.wanted,
        };
        let view = ui::tube::View {
            tube: &self.tube,
            accounts: &self.accounts,
            prefs: &self.prefs,
            pics: &pics,
            positions: &self.positions,
            votes: &self.votes,
            tools: &self.tools,
            now,
            now_playing: self.now_playing.as_ref().filter(|_| self.player.is_some()),
        };
        ui::tube::draw(&canvas, &view);
        let at = Instant::now();
        if matches!(&self.toast, Some((_, until)) if at >= *until) {
            self.toast = None;
        }
        if let Some((text, until)) = &self.toast {
            let left = until.saturating_duration_since(at).as_secs_f32();
            widgets::toast(&canvas, text, (left / 0.3).clamp(0.0, 1.0));
        }
        self.hits = canvas.take_hits();
        self.fetch_pictures();
        if self.toast.is_some() || self.loading() || !self.fetching.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        if let Some(since) = self.closing {
            const FADE: f32 = 0.22;
            let t = (since.elapsed().as_secs_f32() / FADE).min(1.0);
            let ease = t * t * (3.0 - 2.0 * t);
            ui.painter().rect_filled(
                ctx.content_rect(),
                0.0,
                egui::Color32::from_black_alpha((ease * 255.0) as u8),
            );
            if t >= 1.0 && since.elapsed().as_secs_f32() > FADE + 0.05 {
                // A dark frame is on screen: hand over now.
                self.effect(&ctx, Effect::Close);
            } else {
                ctx.request_repaint();
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.sign_in_wait.fetch_add(1, Ordering::SeqCst);
        if let Some(p) = self.player.take() {
            yt::checkpoint_player(&self.data, &p);
            p.stop();
        }
    }
}

/// Where CatTube starts.
enum Start {
    Home,
    /// `--section subscriptions`: open on a tab.
    Section(Section),
    /// `--play VIDEO [--title TITLE]`: play one video, close when it ends.
    Play(String, String),
}

/// Closing while a TV home screen started CatTube (CatosTV sets
/// `CATOSTV_APP_ID` for the apps it opens): ask it to come back first, so
/// what is behind CatTube's window never shows in between. True when it
/// did.
/// Opened by CatosTV, which can put windows in front (`catostv-ctl`).
fn on_catostv() -> bool {
    std::env::var_os("CATOSTV_APP_ID").is_some()
}

fn hand_back_screen() -> bool {
    if std::env::var_os("CATOSTV_APP_ID").is_none() {
        return false;
    }
    let asked = std::process::Command::new("catostv-ctl")
        .arg("escape")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if asked {
        // The switch takes a moment; this window is already out of sight,
        // so waiting longer before it goes costs nothing.
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    asked
}

/// Add where videos stopped to `positions.conf` (read, merge, write: the
/// phone-remote service writes it too).
fn save_positions(data: &std::path::Path, ended: &[(String, f64, Option<f64>)]) {
    if ended.is_empty() {
        return;
    }
    let path = data.join("positions.conf");
    let mut list = std::fs::read_to_string(&path)
        .map(|t| player::parse_positions(&t))
        .unwrap_or_default();
    for (id, pos, dur) in ended {
        player::remember(&mut list, id, *pos, *dur);
    }
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(&path, player::positions_text(&list));
}

/// `--feed`: the newest videos of a list, one per line, for a TV home
/// screen. Exit 2 when not signed in, 1 when YouTube did not answer.
fn feed(which: &str) -> i32 {
    let config = cattube_core::env::config_dir();
    let accounts = account::load(&config);
    let Some(a) = accounts.active() else {
        return 2;
    };
    let p = prefs::load(&config);
    let ctx = ytc::context(p.language.key(), &p.region);
    let refresh = Some(a.refresh_token.as_str());
    let page = match which {
        "home" | "recommended" => yt::page(&ctx, ytc::feeds::HOME, refresh).map(|mut p| {
            ytc::tidy_home(&mut p);
            p
        }),
        // Every channel's newest uploads, newest first.
        _ => yt::subscription_feeds(&ctx, refresh).map(|(_, uploads)| ytc::Page {
            shelves: vec![ytc::Shelf {
                title: String::new(),
                tiles: cattube_core::subs::newest(&uploads, 24),
                continuation: None,
                more: None,
            }],
            ..ytc::Page::default()
        }),
    };
    let page = match page {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cattube: {e}");
            return 1;
        }
    };
    let clean = |s: &str| {
        s.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
    };
    for t in page.tiles().into_iter().filter(|t| t.playable()).take(24) {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            t.id,
            clean(&t.title),
            clean(&t.byline),
            clean(&t.meta),
            clean(&t.badge),
            clean(&t.thumb)
        );
    }
    0
}

fn renderer() -> (eframe::Renderer, bool) {
    match std::env::var("CATTUBE_RENDERER").ok().as_deref() {
        Some("glow") => (eframe::Renderer::Glow, true),
        Some("wgpu") => (eframe::Renderer::Wgpu, true),
        _ => (eframe::Renderer::Wgpu, false),
    }
}

const HELP: &str = "cattube {VERSION}: a native Linux YouTube app for TV screens
and remotes. https://github.com/coderastic/CatTube

Usage: cattube [--windowed] [--section NAME | --play VIDEO_ID]
       cattube --feed subscriptions|home

  --section NAME   open on home, subscriptions, history, playlists,
                   channels or search
  --play VIDEO_ID  play one video, then close (--title TITLE names it)
  --remote         keep this TV online for the YouTube phone app: a phone
                   paired with 'Link with TV code' (the code is in
                   Settings, or --tv-code) or by casting picks what plays
  --tv-code        print the code for the phone's 'Link with TV code'
  --pair CODE      pair the phone that cast to this TV (its pairing code)
  --stop           close the player
  --feed LIST      print the newest videos of a list (signed in) as
                   tab-separated lines: id, title, channel, facts, length,
                   picture; no window (for TV home screens)

Keys: arrows move, Enter = OK (hold for the video menu), Esc/Backspace = Back.
Settings and accounts live in ~/.config/cattube/; yt-dlp, Deno and
watch positions in ~/.local/share/cattube/.";

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("cattube {}", cattube_core::env::version());
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "{}",
            HELP.replace("{VERSION}", cattube_core::env::version())
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--remote") {
        std::process::exit(remote::run());
    }
    if args.iter().any(|a| a == "--stop") {
        // Close the player (a cast was ended from the phone).
        let _ = cattube_core::mpv::ipc_request(
            &cattube_core::player::player_socket(),
            &[cattube_core::mpv::Arg::Str("quit")],
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--tv-code") {
        match remote::tv_code(&cattube_core::env::config_dir()) {
            Ok(c) => println!("{}", cattube_core::lounge::format_code(&c)),
            Err(e) => {
                eprintln!("cattube: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--pair") {
        let code = args.get(i + 1).map(String::as_str).unwrap_or("");
        if let Err(e) = remote::register(&cattube_core::env::config_dir(), code) {
            eprintln!("cattube: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--feed") {
        std::process::exit(feed(
            args.get(i + 1)
                .map(String::as_str)
                .unwrap_or("subscriptions"),
        ));
    }
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let start = if let Some(id) = value("--play").filter(|v| {
        v.len() == 11
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }) {
        let title = value("--title").unwrap_or_default();
        Start::Play(id, title)
    } else if let Some(s) = value("--section") {
        Section::ALL
            .into_iter()
            .find(|x| x.label().eq_ignore_ascii_case(&s))
            .map_or(Start::Home, Start::Section)
    } else {
        Start::Home
    };
    let windowed = args.iter().any(|a| a == "--windowed")
        || std::env::var("CATTUBE_WINDOWED").is_ok_and(|v| v == "1");
    let (renderer, explicit) = renderer();
    let viewport = egui::ViewportBuilder::default()
        .with_title("CatTube")
        .with_app_id(yt::APP_WINDOW)
        .with_decorations(windowed)
        .with_fullscreen(!windowed)
        .with_inner_size([1280.0, 720.0]);
    let options = eframe::NativeOptions {
        viewport,
        renderer,
        ..Default::default()
    };
    let start = std::cell::Cell::new(Some(start));
    let result = eframe::run_native(
        "CatTube",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, start.take().unwrap_or(Start::Home))))),
    );
    if let Err(e) = &result
        && !explicit
    {
        eprintln!("cattube: wgpu renderer failed ({e}); retrying with OpenGL");
        if let Ok(exe) = std::env::current_exe() {
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(exe)
                .args(std::env::args_os().skip(1))
                .env("CATTUBE_RENDERER", "glow")
                .exec();
            eprintln!("cattube: could not restart: {err}");
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_replies_follow_the_current_query_and_request() {
        let (mut tube, _) = Tube::open(Ctx::default());
        tube.header = true;
        tube.header_index = Section::ALL
            .iter()
            .position(|s| *s == Section::Search)
            .unwrap();
        tube.handle(Action::Ok, Ctx::default(), &|_| false);
        if let Some(Screen::Search { osk, .. }) = tube.stack.last_mut() {
            osk.set_text("new query");
        }
        assert!(search_matches(&tube, 2, 2, "new query"));
        assert!(!search_matches(&tube, 2, 1, "new query"));
        assert!(!search_matches(&tube, 2, 2, "old query"));
        tube.stack.pop();
        assert!(!search_matches(&tube, 2, 2, "new query"));
    }
}
