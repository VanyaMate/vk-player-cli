use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, MediaKeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph},
    Terminal,
};
use serde::Deserialize;
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MPV_PIPE_PATH: &str = r"\\.\pipe\vk_player_mpv_ipc";

static SHOULD_EXIT: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> i32 {
    SHOULD_EXIT.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(150));
    1
}

#[derive(Deserialize, Debug)]
struct WebTokenResponse {
    #[serde(rename = "type")]
    resp_type: String,
    data: Option<WebTokenAuth>,
}

#[derive(Deserialize, Debug)]
struct WebTokenAuth {
    access_token: String,
    user_id: Option<i64>,
}

#[derive(Deserialize, Debug)]
struct VkResponse<T> {
    response: Option<T>,
    error: Option<VkError>,
}

#[derive(Deserialize, Debug)]
struct VkError {
    error_code: i32,
    error_msg: String,
}

#[derive(Deserialize, Debug)]
struct ListWrapper<T> {
    items: Vec<T>,
}

#[derive(Deserialize, Debug, Clone)]
struct AudioTrack {
    id: i64,
    owner_id: i64,
    artist: String,
    title: String,
    url: String,
    #[serde(default)]
    duration: u64,
}

#[derive(Deserialize, Debug, Clone)]
struct AudioPlaylist {
    id: i64,
    owner_id: i64,
    title: String,
    #[serde(default)]
    count: u32,
}

#[derive(PartialEq, Clone, Copy)]
enum PlayMode {
    MyAudio,
    Recommendations,
    VkMix,
    Playlists,
    Search,
}

struct App {
    exe_dir: PathBuf,
    cookies: String,
    token: String,
    user_id: i64,
    tracks: Vec<AudioTrack>,
    playlists: Vec<AudioPlaylist>,
    viewing_playlist_list: bool,
    state: ListState,
    current_playing: String,
    mpv_process: Option<Child>,
    is_playing: bool,
    is_paused: bool,
    time_pos: f64,
    duration: f64,
    last_ipc_poll: Instant,
    mode: PlayMode,
    is_searching: bool,
    search_input: String,
    active_track_title: String,
}

type AppResult<T> = Result<T, Box<dyn std::error::Error>>;
type TrackVec = Vec<AudioTrack>;
type PlaylistVec = Vec<AudioPlaylist>;
type ListItemVec = Vec<ListItem<'static>>;
impl App {
    fn new(exe_dir: PathBuf, cookies: String, token: String, user_id: i64, tracks: TrackVec) -> Self {
        let mut state = ListState::default();
        if !tracks.is_empty() {
            state.select(Some(0));
        }
        Self {
            exe_dir,
            cookies,
            token,
            user_id,
            tracks,
            playlists: Vec::new(),
            viewing_playlist_list: false,
            state,
            current_playing: String::from("Готов к работе"),
            active_track_title: String::from("Ничего не играет"),
            mpv_process: None,
            is_playing: false,
            is_paused: false,
            time_pos: 0.0,
            duration: 0.0,
            last_ipc_poll: Instant::now(),
            mode: PlayMode::MyAudio,
            is_searching: false,
            search_input: String::new(),
        }
    }

    fn current_list_len(&self) -> usize {
        if self.mode == PlayMode::Playlists && self.viewing_playlist_list {
            self.playlists.len()
        } else {
            self.tracks.len()
        }
    }

    fn next(&mut self) {
        let len = self.current_list_len();
        if len == 0 {
            return;
        }
        let i = match self.state.selected() {
            Some(i) => {
                if self.mode == PlayMode::VkMix && !self.viewing_playlist_list && i + 2 >= len {
                    self.append_mix_tracks();
                }
                if i >= self.current_list_len() - 1 {
                    0
                } else {
                    i + 1
                }
            }
            None => 0,
        };
        self.state.select(Some(i));
    }

    fn previous(&mut self) {
        let len = self.current_list_len();
        if len == 0 {
            return;
        }
        let i = match self.state.selected() {
            Some(i) => {
                if i == 0 {
                    len - 1
                } else {
                    i - 1
                }
            }
            None => 0,
        };
        self.state.select(Some(i));
    }

    fn send_mpv_command(&self, json_cmd: &str) -> Option<serde_json::Value> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(MPV_PIPE_PATH)
            .ok()?;

        let msg = format!("{}\n", json_cmd);
        file.write_all(msg.as_bytes()).ok()?;
        file.flush().ok()?;

        let mut reader = BufReader::new(file);
        let mut line = String::new();
        for _ in 0..5 {
            line.clear();
            if reader.read_line(&mut line).ok()? == 0 {
                break;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                if val.get("error").is_some() {
                    return Some(val);
                }
            }
        }
        None
    }

    fn toggle_pause(&mut self) {
        if !self.is_playing {
            return;
        }
        if self.send_mpv_command(r#"{"command": ["cycle", "pause"]}"#).is_some() {
            self.is_paused = !self.is_paused;
            if self.is_paused {
                self.active_track_title = self.active_track_title.replacen("▶ ", "⏸ [Пауза] ", 1);
            } else {
                self.active_track_title = self.active_track_title.replacen("⏸ [Пауза] ", "▶ ", 1);
            }
        }
    }

    fn seek_relative(&mut self, seconds: i32) {
        if !self.is_playing {
            return;
        }
        let cmd = format!(r#"{{"command": ["seek", {}, "relative"]}}"#, seconds);
        let _ = self.send_mpv_command(&cmd);
        self.update_progress();
    }

    fn update_progress(&mut self) {
        if !self.is_playing {
            return;
        }
        if let Some(val) = self.send_mpv_command(r#"{"command": ["get_property", "time-pos"]}"#) {
            if let Some(pos) = val.get("data").and_then(|d| d.as_f64()) {
                self.time_pos = pos;
            }
        }
        if let Some(val) = self.send_mpv_command(r#"{"command": ["get_property", "duration"]}"#) {
            if let Some(dur) = val.get("data").and_then(|d| d.as_f64()) {
                self.duration = dur;
            }
        }
    }

    fn refresh_token(&mut self) -> Result<(), String> {
        self.current_playing = String::from("Токен истек, обновляем...");
        match get_fresh_token(&self.cookies) {
            Ok((new_token, uid)) => {
                self.token = new_token;
                if uid != 0 {
                    self.user_id = uid;
                }
                let _ = fs::write(self.exe_dir.join("token.txt"), &self.token);
                Ok(())
            }
            Err(e) => Err(format!("Ошибка обновления токена: {}", e)),
        }
    }

    fn load_tracks_with_retry(&mut self, method_and_params: &str) -> Result<TrackVec, String> {
        for attempt in 0..2 {
            let client = reqwest::blocking::Client::builder()
                .user_agent(USER_AGENT)
                .build()
                .map_err(|e| e.to_string())?;

            let base_url = concat!("https://", "api.vk.ru", "/method/");
            let url = format!(
                "{}{}&access_token={}&v=5.131",
                base_url,
                method_and_params,
                self.token.trim()
            );

            let resp: VkResponse<ListWrapper<AudioTrack>> = client
                .get(&url)
                .send()
                .map_err(|e| e.to_string())?
                .json()
                .map_err(|e| e.to_string())?;

            if let Some(err) = resp.error {
                if err.error_code == 5 && attempt == 0 {
                    self.refresh_token()?;
                    continue;
                }
                return Err(format!("Ошибка ВК ({}): {}", err.error_code, err.error_msg));
            }

            if let Some(list) = resp.response {
                return Ok(list.items);
            }
            return Ok(Vec::new());
        }
        Err("Не удалось загрузить треки".to_string())
    }

    fn load_playlists_with_retry(&mut self) -> Result<PlaylistVec, String> {
        for attempt in 0..2 {
            let client = reqwest::blocking::Client::builder()
                .user_agent(USER_AGENT)
                .build()
                .map_err(|e| e.to_string())?;

            let base_url = concat!("https://", "api.vk.ru", "/method/audio.getPlaylists?owner_id=");
            let url = format!(
                "{}{}&count=100&access_token={}&v=5.131",
                base_url,
                self.user_id,
                self.token.trim()
            );

            let resp: VkResponse<ListWrapper<AudioPlaylist>> = client
                .get(&url)
                .send()
                .map_err(|e| e.to_string())?
                .json()
                .map_err(|e| e.to_string())?;

            if let Some(err) = resp.error {
                if err.error_code == 5 && attempt == 0 {
                    self.refresh_token()?;
                    continue;
                }
                return Err(format!("Ошибка ВК ({}): {}", err.error_code, err.error_msg));
            }

            if let Some(list) = resp.response {
                return Ok(list.items);
            }
            return Ok(Vec::new());
        }
        Err("Не удалось загрузить плейлисты".to_string())
    }
    fn switch_to_my_audio(&mut self) {
        self.mode = PlayMode::MyAudio;
        self.viewing_playlist_list = false;
        self.current_playing = String::from("Загрузка Моих аудио...");
        if let Ok(list) = self.load_tracks_with_retry("audio.get?count=100") {
            self.tracks = list;
            self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
            self.current_playing = String::from("Загружены Мои аудио");
        }
    }

    fn switch_to_recommendations(&mut self) {
        self.mode = PlayMode::Recommendations;
        self.viewing_playlist_list = false;
        self.current_playing = String::from("Загрузка Рекомендаций...");
        if let Ok(list) = self.load_tracks_with_retry("audio.getRecommendations?count=100") {
            self.tracks = list;
            self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
            self.current_playing = String::from("Загружены Рекомендации");
        }
    }

    fn switch_to_vk_mix(&mut self) {
        self.mode = PlayMode::VkMix;
        self.viewing_playlist_list = false;
        self.current_playing = String::from("Запуск VK Mix...");
        let seed_track = self.state.selected().and_then(|i| self.tracks.get(i)).cloned();
        let query = if let Some(t) = seed_track {
            format!("audio.getRecommendations?target_audio={}_{}&count=30&shuffle=1", t.owner_id, t.id)
        } else {
            String::from("audio.getRecommendations?count=30&shuffle=1")
        };

        if let Ok(list) = self.load_tracks_with_retry(&query) {
            self.tracks = list;
            if !self.tracks.is_empty() {
                self.state.select(Some(0));
                self.play_selected();
            }
        }
    }

    fn switch_to_playlists(&mut self) {
        self.mode = PlayMode::Playlists;
        self.viewing_playlist_list = true;
        self.current_playing = String::from("Загрузка списка плейлистов...");
        match self.load_playlists_with_retry() {
            Ok(list) => {
                self.playlists = list;
                self.state.select(if self.playlists.is_empty() { None } else { Some(0) });
                self.current_playing = format!("Выберите плейлист (Enter) — найдено: {}", self.playlists.len());
            }
            Err(e) => self.current_playing = e,
        }
    }

    fn open_selected_playlist(&mut self) {
        let pl = match self.state.selected().and_then(|i| self.playlists.get(i)).cloned() {
            Some(p) => p,
            None => return,
        };
        self.current_playing = format!("Загрузка плейлиста «{}»...", pl.title);
        let query = format!(
            "audio.get?owner_id={}&album_id={}&count=200",
            pl.owner_id, pl.id
        );
        match self.load_tracks_with_retry(&query) {
            Ok(list) => {
                self.tracks = list;
                self.viewing_playlist_list = false;
                self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
                self.current_playing = format!("Плейлист «{}» ({} треков)", pl.title, self.tracks.len());
            }
            Err(e) => self.current_playing = e,
        }
    }

    fn append_mix_tracks(&mut self) {
        if let Some(last) = self.tracks.last().cloned() {
            let query = format!(
                "audio.getRecommendations?target_audio={}_{}&count=20&shuffle=1",
                last.owner_id, last.id
            );
            if let Ok(mut more) = self.load_tracks_with_retry(&query) {
                self.tracks.append(&mut more);
            }
        }
    }

    fn execute_search(&mut self) {
        let q = self.search_input.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.mode = PlayMode::Search;
        self.viewing_playlist_list = false;
        self.current_playing = format!("Поиск: {}...", q);
        let encoded_q: String = q.bytes().map(|b| format!("%{:02X}", b)).collect();
        let query = format!("audio.search?q={}&count=100&auto_complete=1", encoded_q);

        if let Ok(list) = self.load_tracks_with_retry(&query) {
            self.tracks = list;
            self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
            self.current_playing = format!("Найдено треков: {}", self.tracks.len());
        }
    }

    fn get_fresh_track_url(&mut self, owner_id: i64, id: i64) -> Result<String, String> {
        let audio_id = format!("{}_{}", owner_id, id);

        for attempt in 0..2 {
            let client = reqwest::blocking::Client::builder()
                .user_agent(USER_AGENT)
                .build()
                .map_err(|e| e.to_string())?;

            let base_url = concat!("https://", "api.vk.ru", "/method/audio.getById?access_token=");
            let url = format!("{}{}&audios={}&v=5.131", base_url, self.token.trim(), audio_id);

            let resp: VkResponse<TrackVec> = client
                .get(&url)
                .send()
                .map_err(|e| e.to_string())?
                .json()
                .map_err(|e| e.to_string())?;

            if let Some(err) = resp.error {
                if err.error_code == 5 && attempt == 0 {
                    self.refresh_token()?;
                    continue;
                }
                return Err(format!("Ошибка ВК ({}): {}", err.error_code, err.error_msg));
            }

            if let Some(items) = resp.response {
                if let Some(track) = items.into_iter().next() {
                    return Ok(track.url);
                }
            }
            return Err("Трек не найден в ответе ВК".to_string());
        }

        Err("Не удалось получить ссылку после обновления токена".to_string())
    }

    fn handle_enter(&mut self) {
        if self.mode == PlayMode::Playlists && self.viewing_playlist_list {
            self.open_selected_playlist();
        } else {
            self.play_selected();
        }
    }

    fn play_selected(&mut self) {
        if self.mode == PlayMode::Playlists && self.viewing_playlist_list {
            return;
        }
        let track = match self.state.selected().and_then(|i| self.tracks.get(i)).cloned() {
            Some(t) => t,
            None => return,
        };

        if track.url.is_empty() {
            self.current_playing = format!("Недоступен (изъят): {} - {}", track.artist, track.title);
            self.is_playing = false;
            return;
        }

        self.stop_playback();

        let fresh_url = match self.get_fresh_track_url(track.owner_id, track.id) {
            Ok(u) if !u.is_empty() => u,
            Ok(_) => {
                self.current_playing = format!("Ссылка пуста: {} - {}", track.artist, track.title);
                return;
            }
            Err(err_msg) => {
                self.current_playing = err_msg;
                return;
            }
        };

        let mpv_path = self.exe_dir.join("mpv.exe");
        let ipc_arg = format!("--input-ipc-server={}", MPV_PIPE_PATH);

        let child = Command::new(mpv_path)
            .arg("--no-video")
            .arg("--really-quiet")
            .arg("--loop-file=no")
            .arg("--loop-playlist=no")
            .arg(&ipc_arg)
            .arg(&fresh_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();

        match child {
            Ok(proc) => {
                self.mpv_process = Some(proc);
                self.is_playing = true;
                self.is_paused = false;
                self.time_pos = 0.0;
                self.duration = track.duration as f64;
                let title = format!("▶ {} — {}", track.artist, track.title);
                self.current_playing = title.clone();
                self.active_track_title = title;
            }
            Err(_) => {
                self.current_playing = String::from("Ошибка: не найден mpv.exe рядом с программой!");
            }
        }

    }

    fn stop_playback(&mut self) {
        self.is_playing = false;
        self.is_paused = false;
        self.time_pos = 0.0;
        self.duration = 0.0;
        if let Some(mut child) = self.mpv_process.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.current_playing = String::from("⏹ Остановлено");
        self.active_track_title = String::from("Ничего не играет");
    }

    fn check_playback_finished(&mut self) {
        if !self.is_playing {
            return;
        }
        if let Some(child) = &mut self.mpv_process {
            if let Ok(Some(_status)) = child.try_wait() {
                self.mpv_process = None;
                self.is_playing = false;
                self.is_paused = false;
                self.next();
                self.play_selected();
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop_playback();
    }
}
fn format_time(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{:02}:{:02}", m, s)
}

fn get_exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn get_fresh_token(cookies: &str) -> AppResult<(String, i64)> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .build()?;

    let login_url = concat!("https://", "login.vk.ru", "/?act=web_token");
    let origin_url = concat!("https://", "vk.ru");
    let referer_url = concat!("https://", "vk.ru", "/");

    let clean_cookies = cookies.replace(['\r', '\n'], "").trim().to_string();

    let params = [
        ("version", "1"),
        ("app_id", "6287487"),
        ("v", "5.163"),
    ];

    let raw_text = client
        .post(login_url)
        .header("Cookie", clean_cookies)
        .header("Origin", origin_url)
        .header("Referer", referer_url)
        .header("Accept", "*/*")
        .header("Accept-Language", "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7")
        .header("Sec-Fetch-Dest", "empty")
        .header("Sec-Fetch-Mode", "cors")
        .header("Sec-Fetch-Site", "same-site")
        .form(&params)
        .send()?
        .text()?;

    let resp: WebTokenResponse = serde_json::from_str(&raw_text)?;

    if resp.resp_type == "okay" {
        if let Some(auth) = resp.data {
            return Ok((auth.access_token, auth.user_id.unwrap_or(0)));
        }
    }

    Err("Не удалось получить токен через cookies.txt".into())
}

fn fetch_initial_tracks(token: &str) -> AppResult<TrackVec> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .build()?;

    let base_url = concat!("https://", "api.vk.ru", "/method/audio.get?access_token=");
    let url = format!("{}{}&v=5.131&count=100", base_url, token.trim());

    let resp: VkResponse<ListWrapper<AudioTrack>> = client.get(&url).send()?.json()?;

    if let Some(err) = resp.error {
        return Err(format!("Ошибка API ВК ({}): {}", err.error_code, err.error_msg).into());
    }

    Ok(resp.response.map(|r| r.items).unwrap_or_default())
}

fn main() -> AppResult<()> {
    let exe_dir = get_exe_dir();
    let cookies_path = exe_dir.join("cookies.txt");
    let token_path = exe_dir.join("token.txt");

    let cookies = fs::read_to_string(&cookies_path)
        .unwrap_or_else(|_| panic!("Не найден файл cookies.txt рядом с программой ({:?})", cookies_path));

    println!("Получение свежего токена...");
    let (token, user_id) = get_fresh_token(&cookies)?;
    let _ = fs::write(&token_path, &token);

    println!("Загрузка аудиозаписей из ВК...");
    let tracks = fetch_initial_tracks(&token)?;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(exe_dir, cookies, token, user_id, tracks);

    unsafe {
        SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        RegisterHotKey(std::ptr::null_mut(), 1, 0, VK_MEDIA_NEXT_TRACK as u32);
        RegisterHotKey(std::ptr::null_mut(), 2, 0, VK_MEDIA_PREV_TRACK as u32);
        RegisterHotKey(std::ptr::null_mut(), 3, 0, VK_MEDIA_STOP as u32);
        RegisterHotKey(std::ptr::null_mut(), 4, 0, VK_MEDIA_PLAY_PAUSE as u32);
    }

    loop {
        if SHOULD_EXIT.load(Ordering::SeqCst) {
            app.stop_playback();
            break;
        }

        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), WM_HOTKEY, WM_HOTKEY, PM_REMOVE) != 0 {
                match msg.wParam {
                    1 => {
                        app.next();
                        app.play_selected();
                    }
                    2 => {
                        app.previous();
                        app.play_selected();
                    }
                    3 => app.stop_playback(),
                    4 => app.toggle_pause(),
                    _ => {}
                }
            }
        }

        app.check_playback_finished();

        if app.is_playing && !app.is_paused && app.last_ipc_poll.elapsed() >= Duration::from_millis(500) {
            app.update_progress();
            app.last_ipc_poll = Instant::now();
        }

        terminal.draw(|f| {
            // 3 вертикальные зоны: верхняя панель (3), список (остаток), текущий трек (4)
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(3),
                    Constraint::Length(4),
                ])
                .split(f.area());

            // Делим верхнюю панель на левую (режимы) и правую (статус) части
            let top_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(65),
                    Constraint::Percentage(35),
                ])
                .split(chunks[0]);

            let mode_name = match app.mode {
                PlayMode::MyAudio => "[1] Мои",
                PlayMode::Recommendations => "[2] Реком.",
                PlayMode::VkMix => "[3] Mix",
                PlayMode::Playlists => "[4] Плейлисты",
                PlayMode::Search => "[/] Поиск",
            };

            let top_text = if app.is_searching {
                format!("Поиск (Enter - найти, Esc - отмена): {}_", app.search_input)
            } else {
                format!("Текущее:({}) [1] Мои | [2] Реком | [3] Mix | [4] Плейл | [/] Поиск", mode_name)
            };

            let top_bar = Paragraph::new(top_text)
                .style(if app.is_searching { Style::default().fg(Color::Yellow) } else { Style::default() })
                .block(Block::default().borders(Borders::ALL).title(" [Space] Пауза | [←/→] ±10с | [Q] Выход "));
            f.render_widget(top_bar, top_chunks[0]);

            // Правый верхний угол: Статус / Loader / Ошибки
            let status_bar = Paragraph::new(app.current_playing.as_str())
                .style(Style::default().fg(Color::Yellow))
                .block(Block::default().borders(Borders::ALL).title(" Статус "));
            f.render_widget(status_bar, top_chunks[1]);

            // Центральный список
            let (list_title, items): (&str, ListItemVec) = if app.mode == PlayMode::Playlists && app.viewing_playlist_list {
                let pl_items = app
                    .playlists
                    .iter()
                    .enumerate()
                    .map(|(idx, p)| {
                        ListItem::new(format!("{}. 📁 {} ({} треков)", idx + 1, p.title, p.count))
                    })
                    .collect();
                (" Ваши плейлисты (Enter - открыть) ", pl_items)
            } else {
                let tr_items = app
                    .tracks
                    .iter()
                    .enumerate()
                    .map(|(idx, t)| {
                        let prefix = if t.url.is_empty() { "[X] " } else { "" };
                        ListItem::new(format!("{}. {}{} - {}", idx + 1, prefix, t.artist, t.title))
                    })
                    .collect();
                (" Список треков (Enter - играть) ", tr_items)
            };

            let list = List::new(items)
                .block(Block::default().borders(Borders::ALL).title(list_title))
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White).add_modifier(Modifier::BOLD))
                .highlight_symbol(">> ");

            f.render_stateful_widget(list, chunks[1], &mut app.state);

            // Нижний блок: "Текущий трек" с рамкой вокруг названия, времени и пустого прогресс-бара
            let player_block = Block::default()
                .borders(Borders::ALL)
                .title(" Текущий трек ");
            let inner_area = player_block.inner(chunks[2]);
            f.render_widget(player_block, chunks[2]);

            // Делим внутренность рамки на 2 строки: верхняя (текст) и нижняя (полоса прогресса)
            let player_rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(1),
                ])
                .split(inner_area);

            let info_cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Min(10),
                    Constraint::Length(15),
                ])
                .split(player_rows[0]);

            let track_title_widget = Paragraph::new(app.active_track_title.as_str())
                .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD));
            f.render_widget(track_title_widget, info_cols[0]);

            let time_text = format!("{} / {}", format_time(app.time_pos), format_time(app.duration));
            let time_widget = Paragraph::new(time_text)
                .alignment(Alignment::Right)
                .style(Style::default().fg(Color::LightBlue));
            f.render_widget(time_widget, info_cols[1]);

            let ratio = if app.duration > 0.0 {
                (app.time_pos / app.duration).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let gauge = Gauge::default()
                .gauge_style(
                    Style::default()
                        .fg(Color::LightBlue)
                        .bg(Color::Rgb(20, 20, 25)),
                )
                .ratio(ratio)
                .label(""); // Ничего не помещаем внутрь прогресс-бара
            f.render_widget(gauge, player_rows[1]);
        })?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    if app.is_searching {
                        match key.code {
                            KeyCode::Enter => {
                                app.is_searching = false;
                                app.execute_search();
                            }
                            KeyCode::Esc => {
                                app.is_searching = false;
                            }
                            KeyCode::Backspace => {
                                app.search_input.pop();
                            }
                            KeyCode::Char(c) => {
                                app.search_input.push(c);
                            }
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Char('й') | KeyCode::Char('Й') => break,
                            KeyCode::Down => app.next(),
                            KeyCode::Up => app.previous(),
                            KeyCode::Enter => app.handle_enter(),
                            KeyCode::Char(' ') => app.toggle_pause(),
                            KeyCode::Right => app.seek_relative(10),
                            KeyCode::Left => app.seek_relative(-10),
                            KeyCode::Media(MediaKeyCode::TrackNext) => {
                                app.next();
                                app.play_selected();
                            }
                            KeyCode::Media(MediaKeyCode::TrackPrevious) => {
                                app.previous();
                                app.play_selected();
                            }
KeyCode::Media(MediaKeyCode::PlayPause) => app.toggle_pause(),
KeyCode::Media(MediaKeyCode::Stop) => app.stop_playback(),
KeyCode::Char('1') => app.switch_to_my_audio(),
KeyCode::Char('2') => app.switch_to_recommendations(),
KeyCode::Char('3') => app.switch_to_vk_mix(),
KeyCode::Char('4') => app.switch_to_playlists(),
KeyCode::Char('/') | KeyCode::Char('.') => {
app.is_searching = true;
app.search_input.clear();
}
_ => {}
}
}
}
}
}
}
disable_raw_mode()?;
execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
terminal.show_cursor()?;
Ok(())
}