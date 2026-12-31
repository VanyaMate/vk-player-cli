use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, MediaKeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph},
    Terminal,
};
use serde::Deserialize;
use std::{
    collections::HashSet,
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
enum ViewState {
    TrackList,
    PlaylistSubmenu,
    PlaylistList,
    SearchSubmenu,
}

#[derive(PartialEq, Clone, Copy)]
enum InputMode {
    None,
    SearchTracks,
    UserAudioId,
    UserPlaylistsId,
}

struct App {
    exe_dir: PathBuf,
    cookies: String,
    token: String,
    user_id: i64,
    my_track_ids: HashSet<i64>,
    tracks: Vec<AudioTrack>,
    playlists: Vec<AudioPlaylist>,
    search_history: Vec<String>,
    view: ViewState,
    list_header: String,
    is_mix_mode: bool,
    state: ListState,
    status_msg: String,
    active_track_title: String,
    playing_track_id: Option<(i64, i64)>,
    mpv_process: Option<Child>,
    is_playing: bool,
    is_paused: bool,
    volume: i32,
    time_pos: f64,
    duration: f64,
    last_ipc_poll: Instant,
    input_mode: InputMode,
    input_buffer: String,
}

type AppResult<T> = Result<T, Box<dyn std::error::Error>>;
type TrackVec = Vec<AudioTrack>;
type PlaylistVec = Vec<AudioPlaylist>;
type ListItemVec = Vec<ListItem<'static>>;
type TrackListResp = VkResponse<ListWrapper<AudioTrack>>;
type PlaylistListResp = VkResponse<ListWrapper<AudioPlaylist>>;
type TrackByIdResp = VkResponse<TrackVec>;
impl App {
    fn new(exe_dir: PathBuf, cookies: String, token: String, user_id: i64, tracks: TrackVec) -> Self {
        let mut state = ListState::default();
        if !tracks.is_empty() {
            state.select(Some(0));
        }
        let my_track_ids: HashSet<i64> = tracks.iter().map(|t| t.id).collect();
        let history_path = exe_dir.join("search_history.txt");
        let search_history: Vec<String> = fs::read_to_string(history_path)
            .unwrap_or_default()
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Self {
            exe_dir,
            cookies,
            token,
            user_id,
            my_track_ids,
            tracks,
            playlists: Vec::new(),
            search_history,
            view: ViewState::TrackList,
            list_header: String::from(" Мои аудиозаписи "),
            is_mix_mode: false,
            state,
            status_msg: String::from("Готов к работе"),
            active_track_title: String::from("Ничего не играет"),
            playing_track_id: None,
            mpv_process: None,
            is_playing: false,
            is_paused: false,
            volume: 80,
            time_pos: 0.0,
            duration: 0.0,
            last_ipc_poll: Instant::now(),
            input_mode: InputMode::None,
            input_buffer: String::new(),
        }
    }

    fn save_search_history(&mut self, entry: String) {
        self.search_history.retain(|x| x != &entry);
        self.search_history.insert(0, entry);
        if self.search_history.len() > 15 {
            self.search_history.truncate(15);
        }
        let _ = fs::write(
            self.exe_dir.join("search_history.txt"),
            self.search_history.join("\n"),
        );
    }

    fn current_list_len(&self) -> usize {
        match self.view {
            ViewState::TrackList => self.tracks.len(),
            ViewState::PlaylistList => self.playlists.len(),
            ViewState::PlaylistSubmenu => 2,
            ViewState::SearchSubmenu => 2 + self.search_history.len(),
        }
    }

    fn next(&mut self) {
        let len = self.current_list_len();
        if len == 0 {
            return;
        }
        let i = match self.state.selected() {
            Some(i) => {
                if self.view == ViewState::TrackList && self.is_mix_mode && i + 2 >= len {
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

    fn change_volume(&mut self, delta: i32) {
        self.volume = (self.volume + delta).clamp(0, 130);
        if self.is_playing {
            let cmd = format!(r#"{{"command": ["set_property", "volume", {}]}}"#, self.volume);
            let _ = self.send_mpv_command(&cmd);
        }
        self.status_msg = format!("Громкость: {}%", self.volume);
    }

    fn toggle_pause(&mut self) {
        if !self.is_playing {
            return;
        }
        if self.send_mpv_command(r#"{"command": ["cycle", "pause"]}"#).is_some() {
            self.is_paused = !self.is_paused;
            if self.is_paused {
                self.active_track_title = self.active_track_title.replacen("[>] ", "[||] ", 1);
                self.status_msg = String::from("Пауза");
            } else {
                self.active_track_title = self.active_track_title.replacen("[||] ", "[>] ", 1);
                self.status_msg = String::from("Воспроизведение");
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
        self.status_msg = String::from("Обновление токена...");
        match get_fresh_token(&self.cookies) {
            Ok((new_token, uid)) => {
                self.token = new_token;
                if uid != 0 {
                    self.user_id = uid;
                }
                let _ = fs::write(self.exe_dir.join("token.txt"), &self.token);
                Ok(())
            }
            Err(e) => Err(format!("Ошибка токена: {}", e)),
        }
    }

    fn add_selected_to_my_audio(&mut self) {
        if self.view != ViewState::TrackList {
            return;
        }
        let track = match self.state.selected().and_then(|i| self.tracks.get(i)).cloned() {
            Some(t) => t,
            None => return,
        };

        if self.my_track_ids.contains(&track.id) {
            self.status_msg = String::from("Трек уже в ваших аудио");
            return;
        }

        self.status_msg = String::from("Добавление трека...");
        for attempt in 0..2 {
            let client = match reqwest::blocking::Client::builder().user_agent(USER_AGENT).build() {
                Ok(c) => c,
                Err(e) => {
                    self.status_msg = e.to_string();
                    return;
                }
            };

            let base_url = concat!("https://", "api.vk.ru", "/method/audio.add?audio_id=");
            let url = format!(
                "{}{}&owner_id={}&access_token={}&v=5.131",
                base_url,
                track.id,
                track.owner_id,
                self.token.trim()
            );

            let resp: Result<VkResponse<i64>, _> = client.get(&url).send().and_then(|r| r.json());
            match resp {
                Ok(vk_resp) => {
                    if let Some(err) = vk_resp.error {
                        if err.error_code == 5 && attempt == 0 {
                            if self.refresh_token().is_err() {
                                return;
                            }
                            continue;
                        }
                        self.status_msg = format!("Ошибка ВК ({}): {}", err.error_code, err.error_msg);
                        return;
                    }
                    if let Some(new_id) = vk_resp.response {
                        self.my_track_ids.insert(track.id);
                        self.my_track_ids.insert(new_id);
                        self.status_msg = format!("Добавлено: {} - {}", track.artist, track.title);
                        return;
                    }
                }
                Err(e) => {
                    self.status_msg = format!("Ошибка сети: {}", e);
                    return;
                }
            }
        }
    }

    fn delete_selected_from_my_audio(&mut self) {
        if self.view != ViewState::TrackList {
            return;
        }
        let idx = match self.state.selected() {
            Some(i) => i,
            None => return,
        };
        let track = match self.tracks.get(idx).cloned() {
            Some(t) => t,
            None => return,
        };

        if track.owner_id != self.user_id && !self.my_track_ids.contains(&track.id) {
            self.status_msg = String::from("Трека нет в ваших аудио");
            return;
        }

        self.status_msg = String::from("Удаление трека...");
        for attempt in 0..2 {
            let client = match reqwest::blocking::Client::builder().user_agent(USER_AGENT).build() {
                Ok(c) => c,
                Err(e) => {
                    self.status_msg = e.to_string();
                    return;
                }
            };

            let base_url = concat!("https://", "api.vk.ru", "/method/audio.delete?audio_id=");
            let url = format!(
                "{}{}&owner_id={}&access_token={}&v=5.131",
                base_url,
                track.id,
                self.user_id,
                self.token.trim()
            );

            let resp: Result<VkResponse<i64>, _> = client.get(&url).send().and_then(|r| r.json());
            match resp {
                Ok(vk_resp) => {
                    if let Some(err) = vk_resp.error {
                        if err.error_code == 5 && attempt == 0 {
                            if self.refresh_token().is_err() {
                                return;
                            }
                            continue;
                        }
                        self.status_msg = format!("Ошибка удаления ({}): {}", err.error_code, err.error_msg);
                        return;
                    }
                    if vk_resp.response.is_some() {
                        self.my_track_ids.remove(&track.id);
                        if self.list_header.contains("Мои аудиозаписи") {
                            self.tracks.remove(idx);
                            if self.tracks.is_empty() {
                                self.state.select(None);
                            } else if idx >= self.tracks.len() {
                                self.state.select(Some(self.tracks.len() - 1));
                            }
                        }
                        self.status_msg = format!("Удалено: {} - {}", track.artist, track.title);
                        return;
                    }
                }
                Err(e) => {
                    self.status_msg = format!("Ошибка сети: {}", e);
                    return;
                }
            }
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

            let resp: TrackListResp = client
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

    fn load_playlists_for_owner(&mut self, owner_id: i64) -> Result<PlaylistVec, String> {
        for attempt in 0..2 {
            let client = reqwest::blocking::Client::builder()
                .user_agent(USER_AGENT)
                .build()
                .map_err(|e| e.to_string())?;

            let base_url = concat!("https://", "api.vk.ru", "/method/audio.getPlaylists?owner_id=");
            let url = format!(
                "{}{}&count=100&access_token={}&v=5.131",
                base_url,
                owner_id,
                self.token.trim()
            );

            let resp: PlaylistListResp = client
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
        self.view = ViewState::TrackList;
        self.is_mix_mode = false;
        self.list_header = String::from(" Мои аудиозаписи ");
        self.status_msg = String::from("Загрузка Моих аудио...");
        match self.load_tracks_with_retry("audio.get?count=100") {
            Ok(list) => {
                self.my_track_ids = list.iter().map(|t| t.id).collect();
                self.tracks = list;
                self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
                self.status_msg = format!("Загружено: {} треков", self.tracks.len());
            }
            Err(e) => self.status_msg = e,
        }
    }

    fn switch_to_recommendations(&mut self) {
        self.view = ViewState::TrackList;
        self.is_mix_mode = false;
        self.list_header = String::from(" Рекомендации ");
        self.status_msg = String::from("Загрузка Рекомендаций...");
        match self.load_tracks_with_retry("audio.getRecommendations?count=100") {
            Ok(list) => {
                self.tracks = list;
                self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
                self.status_msg = format!("Загружено: {} треков", self.tracks.len());
            }
            Err(e) => self.status_msg = e,
        }
    }

    fn switch_to_vk_mix(&mut self) {
        self.view = ViewState::TrackList;
        self.is_mix_mode = true;
        self.list_header = String::from(" VK Mix (Бесконечная волна) ");
        self.status_msg = String::from("Запуск VK Mix...");
        let seed_track = self.state.selected().and_then(|i| self.tracks.get(i)).cloned();
        let query = if let Some(t) = seed_track {
            format!("audio.getRecommendations?target_audio={}_{}&count=30&shuffle=1", t.owner_id, t.id)
        } else {
            String::from("audio.getRecommendations?count=30&shuffle=1")
        };

        match self.load_tracks_with_retry(&query) {
            Ok(list) => {
                self.tracks = list;
                if !self.tracks.is_empty() {
                    self.state.select(Some(0));
                    self.play_selected();
                }
            }
            Err(e) => self.status_msg = e,
        }
    }

    fn open_playlist_submenu(&mut self) {
        self.view = ViewState::PlaylistSubmenu;
        self.is_mix_mode = false;
        self.list_header = String::from(" Плейлисты — выберите источник ");
        self.state.select(Some(0));
        self.status_msg = String::from("Выберите пункт и нажмите Enter");
    }

    fn open_search_submenu(&mut self) {
        self.view = ViewState::SearchSubmenu;
        self.is_mix_mode = false;
        self.list_header = String::from(" Поиск и история запросов ");
        self.state.select(Some(0));
        self.status_msg = String::from("Выберите режим или запрос из истории");
    }
    fn load_playlists_menu_action(&mut self, owner_id: i64, label: &str) {
        self.status_msg = format!("Загрузка плейлистов ({})...", label);
        match self.load_playlists_for_owner(owner_id) {
            Ok(list) => {
                self.playlists = list;
                self.view = ViewState::PlaylistList;
                self.list_header = format!(" Плейлисты: {} (Enter - открыть) ", label);
                self.state.select(if self.playlists.is_empty() { None } else { Some(0) });
                self.status_msg = format!("Найдено плейлистов: {}", self.playlists.len());
            }
            Err(e) => self.status_msg = format!("Ошибка: {}", e),
        }
    }

    fn open_selected_playlist(&mut self) {
        let pl = match self.state.selected().and_then(|i| self.playlists.get(i)).cloned() {
            Some(p) => p,
            None => return,
        };
        self.status_msg = format!("Загрузка плейлиста «{}»...", pl.title);
        let query = format!("audio.get?owner_id={}&album_id={}&count=200", pl.owner_id, pl.id);
        match self.load_tracks_with_retry(&query) {
            Ok(list) => {
                self.tracks = list;
                self.view = ViewState::TrackList;
                self.list_header = format!(" Плейлист: {} ", pl.title);
                self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
                self.status_msg = format!("Треков в плейлисте: {}", self.tracks.len());
            }
            Err(e) => self.status_msg = e,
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

    fn run_track_search(&mut self, query_text: &str) {
        self.status_msg = format!("Поиск: {}...", query_text);
        let encoded_q: String = query_text.bytes().map(|b| format!("%{:02X}", b)).collect();
        let query = format!("audio.search?q={}&count=100&auto_complete=1", encoded_q);
        match self.load_tracks_with_retry(&query) {
            Ok(list) => {
                self.save_search_history(format!("TRACK: {}", query_text));
                self.tracks = list;
                self.view = ViewState::TrackList;
                self.list_header = format!(" Поиск: {} ", query_text);
                self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
                self.status_msg = format!("Найдено: {} треков", self.tracks.len());
            }
            Err(e) => self.status_msg = e,
        }
    }

    fn run_user_audio_load(&mut self, target_id: i64) {
        self.status_msg = format!("Загрузка аудио ID {}...", target_id);
        let query = format!("audio.get?owner_id={}&count=100", target_id);
        match self.load_tracks_with_retry(&query) {
            Ok(list) => {
                self.save_search_history(format!("ID: {}", target_id));
                self.tracks = list;
                self.view = ViewState::TrackList;
                self.list_header = format!(" Аудио пользователя ID {} ", target_id);
                self.state.select(if self.tracks.is_empty() { None } else { Some(0) });
                self.status_msg = format!("Загружено: {} треков", self.tracks.len());
            }
            Err(e) => self.status_msg = format!("Доступ закрыт / {}", e),
        }
    }

    fn submit_input(&mut self) {
        let val = self.input_buffer.trim().to_string();
        let mode = self.input_mode;
        self.input_mode = InputMode::None;

        if val.is_empty() {
            return;
        }

        match mode {
            InputMode::SearchTracks => self.run_track_search(&val),
            InputMode::UserAudioId => match val.parse::<i64>() {
                Ok(target_id) => self.run_user_audio_load(target_id),
                Err(_) => self.status_msg = String::from("Ошибка: введите числовой ID"),
            },
            InputMode::UserPlaylistsId => match val.parse::<i64>() {
                Ok(target_id) => {
                    let label = format!("ID {}", target_id);
                    self.load_playlists_menu_action(target_id, &label);
                }
                Err(_) => self.status_msg = String::from("Ошибка: введите числовой ID"),
            },
            InputMode::None => {}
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

            let resp: TrackByIdResp = client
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
            return Err("Трек не найден".to_string());
        }

        Err("Не удалось получить ссылку".to_string())
    }

    fn handle_enter(&mut self) {
        let idx = self.state.selected().unwrap_or(0);
        match self.view {
            ViewState::TrackList => self.play_selected(),
            ViewState::PlaylistList => self.open_selected_playlist(),
            ViewState::PlaylistSubmenu => {
                if idx == 0 {
                    let uid = self.user_id;
                    self.load_playlists_menu_action(uid, "Мои");
                } else {
                    self.input_mode = InputMode::UserPlaylistsId;
                    self.input_buffer.clear();
                }
            }
            ViewState::SearchSubmenu => {
                if idx == 0 {
                    self.input_mode = InputMode::SearchTracks;
                    self.input_buffer.clear();
                } else if idx == 1 {
                    self.input_mode = InputMode::UserAudioId;
                    self.input_buffer.clear();
                } else if let Some(entry) = self.search_history.get(idx - 2).cloned() {
                    if let Some(q) = entry.strip_prefix("TRACK: ") {
                        self.run_track_search(q);
                    } else if let Some(id_str) = entry.strip_prefix("ID: ") {
                        if let Ok(uid) = id_str.parse::<i64>() {
                            self.run_user_audio_load(uid);
                        }
                    }
                }
            }
        }
    }

    fn play_selected(&mut self) {
        if self.view != ViewState::TrackList {
            return;
        }
        let track = match self.state.selected().and_then(|i| self.tracks.get(i)).cloned() {
            Some(t) => t,
            None => return,
        };

        if track.url.is_empty() {
            self.status_msg = String::from("Трек изъят правообладателем");
            self.is_playing = false;
            return;
        }

        self.stop_playback();

        let fresh_url = match self.get_fresh_track_url(track.owner_id, track.id) {
            Ok(u) if !u.is_empty() => u,
            Ok(_) => {
                self.status_msg = String::from("Ссылка пуста");
                return;
            }
            Err(err_msg) => {
                self.status_msg = err_msg;
                return;
            }
        };

        let mpv_path = self.exe_dir.join("mpv.exe");
        let ipc_arg = format!("--input-ipc-server={}", MPV_PIPE_PATH);
        let vol_arg = format!("--volume={}", self.volume);

        let child = Command::new(mpv_path)
            .arg("--no-video")
            .arg("--really-quiet")
            .arg("--loop-file=no")
            .arg("--loop-playlist=no")
            .arg(&vol_arg)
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
                self.playing_track_id = Some((track.owner_id, track.id));
                self.active_track_title = format!("[>] {} - {}", track.artist, track.title);
                self.status_msg = String::from("Воспроизведение");
            }
            Err(_) => {
                self.status_msg = String::from("Ошибка: не найден mpv.exe!");
            }
        }
    }

    fn stop_playback(&mut self) {
        self.is_playing = false;
        self.is_paused = false;
        self.time_pos = 0.0;
        self.duration = 0.0;
        self.playing_track_id = None;
        if let Some(mut child) = self.mpv_process.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.active_track_title = String::from("Ничего не играет");
        self.status_msg = String::from("Остановлено");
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
                if self.view == ViewState::TrackList {
                    self.next();
                    self.play_selected();
                } else {
                    self.playing_track_id = None;
                    self.active_track_title = String::from("Ничего не играет");
                }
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

    let resp: TrackListResp = client.get(&url).send()?.json()?;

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
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(3),
                    Constraint::Length(4),
                ])
                .split(f.area());

            let c0 = chunks.first().copied().unwrap_or_default();
            let c1 = chunks.get(1).copied().unwrap_or_default();
            let c2 = chunks.get(2).copied().unwrap_or_default();

            let top_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(68),
                    Constraint::Percentage(32),
                ])
                .split(c0);

            let tc0 = top_chunks.first().copied().unwrap_or_default();
            let tc1 = top_chunks.get(1).copied().unwrap_or_default();

            let top_text = match app.input_mode {
                InputMode::SearchTracks => format!("Поиск треков (Enter - найти, Esc - отмена): {}_", app.input_buffer),
                InputMode::UserAudioId => format!("ID пользователя для аудио (Enter, Esc): {}_", app.input_buffer),
                InputMode::UserPlaylistsId => format!("ID пользователя для плейлистов (Enter, Esc): {}_", app.input_buffer),
                InputMode::None => String::from("[1] Мои  [2] Реком.  [3] VK Mix  [4] Плейлисты  [/] Поиск"),
            };

            let is_input_active = app.input_mode != InputMode::None;
            let top_bar = Paragraph::new(top_text)
                .style(if is_input_active { Style::default().fg(Color::Yellow) } else { Style::default() })
                .block(Block::default().borders(Borders::ALL).title(" [Space] Пауза | [<-/->] +-10с | [+/-] Громк | [A] Доб | [D] Удал | [Q] Выход "));
            f.render_widget(top_bar, tc0);

            let status_bar = Paragraph::new(app.status_msg.as_str())
                .style(Style::default().fg(Color::Yellow))
                .block(Block::default().borders(Borders::ALL).title(" Статус "));
            f.render_widget(status_bar, tc1);

            let items: ListItemVec = match app.view {
                ViewState::PlaylistSubmenu => vec![
                    ListItem::new("1. [DIR] Мои плейлисты"),
                    ListItem::new("2. [ID]  Плейлисты по ID пользователя"),
                ],
                ViewState::SearchSubmenu => {
                    let mut list = vec![
                        ListItem::new("1. [SEARCH] Поиск треков по названию"),
                        ListItem::new("2. [USER]   Аудиозаписи по ID пользователя"),
                    ];
                    for (idx, hist) in app.search_history.iter().enumerate() {
                        list.push(ListItem::new(format!("{}. [HIST]   {}", idx + 3, hist)));
                    }
                    list
                }
                ViewState::PlaylistList => app
                    .playlists
                    .iter()
                    .enumerate()
                    .map(|(idx, p)| {
                        ListItem::new(format!("{}. [DIR] {} ({} треков)", idx + 1, p.title, p.count))
                    })
                    .collect(),
                ViewState::TrackList => app
                    .tracks
                    .iter()
                    .enumerate()
                    .map(|(idx, t)| {
                        let is_playing_now = app.playing_track_id == Some((t.owner_id, t.id));
                        let play_mark = if is_playing_now { "[>] " } else { "" };
                        let saved_mark = if app.my_track_ids.contains(&t.id) { "[+] " } else { "" };
                        let unavail_mark = if t.url.is_empty() { "[X] " } else { "" };

                        let line_text = format!(
                            "{}. {}{}{}{} - {}",
                            idx + 1,
                            play_mark,
                            saved_mark,
                            unavail_mark,
                            t.artist,
                            t.title
                        );

                        if is_playing_now {
                            ListItem::new(Line::from(Span::styled(
                                line_text,
                                Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
                            )))
                        } else {
                            ListItem::new(line_text)
                        }
                    })
                    .collect(),
            };

            let list = List::new(items)
                .block(Block::default().borders(Borders::ALL).title(app.list_header.as_str()))
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White).add_modifier(Modifier::BOLD))
                .highlight_symbol(">> ");

            f.render_stateful_widget(list, c1, &mut app.state);

            let player_block = Block::default()
                .borders(Borders::ALL)
                .title(" Текущий трек ");
            let inner_area = player_block.inner(c2);
            f.render_widget(player_block, c2);

            let player_rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(1),
                ])
                .split(inner_area);

            let pr0 = player_rows.first().copied().unwrap_or_default();
            let pr1 = player_rows.get(1).copied().unwrap_or_default();

            let info_cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Min(10),
                    Constraint::Length(25),
                ])
                .split(pr0);

            let ic0 = info_cols.first().copied().unwrap_or_default();
            let ic1 = info_cols.get(1).copied().unwrap_or_default();

            let track_title_widget = Paragraph::new(app.active_track_title.as_str())
                .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD));
            f.render_widget(track_title_widget, ic0);

            let right_info = format!(
                "VOL: {}% | {} / {}",
                app.volume,
                format_time(app.time_pos),
                format_time(app.duration)
            );
            let time_widget = Paragraph::new(right_info)
                .alignment(Alignment::Right)
                .style(Style::default().fg(Color::LightBlue));
            f.render_widget(time_widget, ic1);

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
                .label("");
            f.render_widget(gauge, pr1);
        })?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    if app.input_mode != InputMode::None {
                        match key.code {
                            KeyCode::Enter => app.submit_input(),
                            KeyCode::Esc => {
                                app.input_mode = InputMode::None;
                                app.status_msg = String::from("Ввод отменен");
                            }
KeyCode::Backspace => {
app.input_buffer.pop();
}
KeyCode::Char(c) => {
if app.input_mode == InputMode::SearchTracks {
app.input_buffer.push(c);
} else if c.is_ascii_digit() || c == '-' {
app.input_buffer.push(c);
}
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
KeyCode::Char('+') | KeyCode::Char('=') => app.change_volume(5),
KeyCode::Char('-') | KeyCode::Char('_') => app.change_volume(-5),
KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Char('ф') | KeyCode::Char('Ф') => {
app.add_selected_to_my_audio();
}
KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Char('в') | KeyCode::Char('В') => {
app.delete_selected_from_my_audio();
}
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
KeyCode::Char('4') => app.open_playlist_submenu(),
KeyCode::Char('/') | KeyCode::Char('.') => app.open_search_submenu(),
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