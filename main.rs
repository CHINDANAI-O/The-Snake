//! The Snake — a modern snake game in one Rust file.
//!
//! The game logic runs entirely in Rust; the page only draws and sends keys.
//! The same file builds two ways (std only, no crates):
//!
//! 1. Local server: a tiny HTTP + WebSocket server serves the page.
//!        rustc -O main.rs
//!        ./main            (Windows: .\main.exe)
//!
//! 2. Static web page (e.g. GitHub Pages): the game compiled to WebAssembly,
//!    embedded in one self-contained index.html.
//!        rustup target add wasm32-unknown-unknown
//!        rustc -O --target wasm32-unknown-unknown --crate-type cdylib -C strip=symbols main.rs -o snake.wasm
//!        rustc -O main.rs
//!        ./main --build-web snake.wasm index.html

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(not(target_arch = "wasm32"))]
use std::io::{ErrorKind, Read, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::net::{TcpListener, TcpStream};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicU64;
#[cfg(not(target_arch = "wasm32"))]
use std::thread;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ───────────────────────────── Game ─────────────────────────────

const W: i32 = 24;
const H: i32 = 24;
const MAX_QUEUE: usize = 3;
/// Tick length while playing: the speed never changes.
const TICK_MS: u64 = 120;

/// Best score for the lifetime of the server (shared by all players).
static BEST: AtomicU32 = AtomicU32::new(0);
#[cfg(not(target_arch = "wasm32"))]
static CONN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Dir {
    Up,
    Down,
    Left,
    Right,
}

impl Dir {
    fn delta(self) -> (i32, i32) {
        match self {
            Dir::Up => (0, -1),
            Dir::Down => (0, 1),
            Dir::Left => (-1, 0),
            Dir::Right => (1, 0),
        }
    }
    fn opposite(self) -> Dir {
        match self {
            Dir::Up => Dir::Down,
            Dir::Down => Dir::Up,
            Dir::Left => Dir::Right,
            Dir::Right => Dir::Left,
        }
    }
    fn code(self) -> char {
        match self {
            Dir::Up => 'U',
            Dir::Down => 'D',
            Dir::Left => 'L',
            Dir::Right => 'R',
        }
    }
    fn from_code(c: &str) -> Option<Dir> {
        match c {
            "U" => Some(Dir::Up),
            "D" => Some(Dir::Down),
            "L" => Some(Dir::Left),
            "R" => Some(Dir::Right),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Ready,
    Playing,
    Over,
}

/// xorshift64 — small, fast, good enough for food placement.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// Random value in lo..=hi.
    fn range(&mut self, (lo, hi): (u64, u64)) -> u64 {
        lo + self.below(hi - lo + 1)
    }
}

// Obstacles: appear once the score reaches OBSTACLE_SCORE, blink harmlessly for
// OB_WARN_MS, are deadly for a while, then vanish.
const OBSTACLE_SCORE: u32 = 200;
const OB_WARN_MS: u64 = 1000;
const OB_LIFE_MS: (u64, u64) = (6000, 9000);
const OB_GAP_MS: (u64, u64) = (2500, 4500);
const OB_MAX: usize = 5;
const SMASH_POINTS: u32 = 20;

// Special food: shows up now and then; eating it makes the snake 3 cells wide
// for WIDE_MS, and a wide snake smashes obstacles instead of dying on them.
const SPECIAL_GAP_MS: (u64, u64) = (9000, 16000);
const SPECIAL_LIFE_MS: u64 = 7000;
const SPECIAL_POINTS: u32 = 30;
const WIDE_MS: u64 = 10000;

/// True if two cells are the same or touch (including diagonally).
fn near(a: (i32, i32), b: (i32, i32)) -> bool {
    (a.0 - b.0).abs() <= 1 && (a.1 - b.1).abs() <= 1
}

struct Obstacle {
    cells: Vec<(i32, i32)>,
    arm_at: u64,    // game clock (ms) when it turns deadly
    expire_at: u64, // game clock (ms) when it disappears
}

impl Obstacle {
    fn armed(&self, clock: u64) -> bool {
        clock >= self.arm_at
    }
}

struct Special {
    pos: (i32, i32),
    expire_at: u64,
}

struct Game {
    snake: VecDeque<(i32, i32)>, // front = head
    dir: Dir,
    queue: VecDeque<Dir>,
    food: (i32, i32),
    score: u32,
    state: State,
    rng: Rng,
    clock: u64, // game time in ms; only runs while playing
    obstacles: Vec<Obstacle>,
    next_obstacle_at: u64,
    special: Option<Special>,
    next_special_at: u64,
    wide_until: u64,
    smashed: Vec<(i32, i32)>, // cells smashed on the last tick (for effects)
}

impl Game {
    fn new(seed: u64) -> Self {
        let mut g = Game {
            snake: VecDeque::new(),
            dir: Dir::Right,
            queue: VecDeque::new(),
            food: (0, 0),
            score: 0,
            state: State::Ready,
            rng: Rng::new(seed),
            clock: 0,
            obstacles: Vec::new(),
            next_obstacle_at: 0,
            special: None,
            next_special_at: 0,
            wide_until: 0,
            smashed: Vec::new(),
        };
        g.reset();
        g
    }

    fn reset(&mut self) {
        let (cx, cy) = (W / 2 - 3, H / 2);
        self.snake = VecDeque::from(vec![(cx, cy), (cx - 1, cy), (cx - 2, cy)]);
        self.dir = Dir::Right;
        self.queue.clear();
        self.score = 0;
        self.clock = 0;
        self.obstacles.clear();
        self.next_obstacle_at = 0;
        self.special = None;
        self.next_special_at = self.rng.range(SPECIAL_GAP_MS);
        self.wide_until = 0;
        self.smashed.clear();
        self.spawn_food();
    }

    fn start(&mut self) {
        self.reset();
        self.state = State::Playing;
    }

    fn is_wide(&self) -> bool {
        self.clock < self.wide_until
    }

    fn in_bounds(c: (i32, i32)) -> bool {
        c.0 >= 0 && c.0 < W && c.1 >= 0 && c.1 < H
    }

    fn obstacle_at(&self, c: (i32, i32)) -> bool {
        self.obstacles.iter().any(|o| o.cells.contains(&c))
    }

    /// The cells the snake's body covers: itself, or (when wide) everything
    /// within one cell of any segment, matching the 3-cell-wide drawing.
    fn covers(&self, c: (i32, i32)) -> bool {
        if self.is_wide() {
            self.snake.iter().any(|&s| near(s, c))
        } else {
            self.snake.contains(&c)
        }
    }

    fn is_free(&self, c: (i32, i32)) -> bool {
        Self::in_bounds(c)
            && !self.covers(c)
            && c != self.food
            && self.special.as_ref().map_or(true, |s| s.pos != c)
            && !self.obstacle_at(c)
    }

    fn random_free_cell(&mut self) -> Option<(i32, i32)> {
        let free: Vec<(i32, i32)> = (0..H)
            .flat_map(|y| (0..W).map(move |x| (x, y)))
            .filter(|&c| self.is_free(c))
            .collect();
        if free.is_empty() {
            None
        } else {
            Some(free[self.rng.below(free.len() as u64) as usize])
        }
    }

    /// Places food on a random empty cell. Returns false if the board is full.
    fn spawn_food(&mut self) -> bool {
        self.food = (-1, -1); // so the old spot counts as free
        match self.random_free_cell() {
            Some(c) => {
                self.food = c;
                true
            }
            None => false,
        }
    }

    /// Cells that are too close to the head, or in its way, to drop an obstacle on.
    fn too_close_to_head(&self, c: (i32, i32)) -> bool {
        let (hx, hy) = self.snake[0];
        if (c.0 - hx).abs() + (c.1 - hy).abs() <= 4 {
            return true;
        }
        let (dx, dy) = self.next_dir().delta();
        // Ahead of the head, within one lane either side, up to 8 cells away.
        let along = (c.0 - hx) * dx + (c.1 - hy) * dy;
        let side = ((c.0 - hx) * dy - (c.1 - hy) * dx).abs();
        along > 0 && along <= 8 && side <= 1
    }

    /// Drops one single-cell obstacle on a random free cell away from the head.
    fn spawn_obstacle(&mut self) {
        for _ in 0..40 {
            let c = (self.rng.below(W as u64) as i32, self.rng.below(H as u64) as i32);
            if self.is_free(c) && !self.too_close_to_head(c) {
                let cells = vec![c];
                let life = self.rng.range(OB_LIFE_MS);
                self.obstacles.push(Obstacle {
                    cells,
                    arm_at: self.clock + OB_WARN_MS,
                    expire_at: self.clock + OB_WARN_MS + life,
                });
                return;
            }
        }
    }

    /// Queues a turn; ignores reversals and repeats of the last queued direction.
    fn turn(&mut self, d: Dir) {
        let last = *self.queue.back().unwrap_or(&self.dir);
        if d != last && d != last.opposite() && self.queue.len() < MAX_QUEUE {
            self.queue.push_back(d);
        }
    }

    /// The direction the snake will take on the next tick.
    fn next_dir(&self) -> Dir {
        *self.queue.front().unwrap_or(&self.dir)
    }

    fn game_over(&mut self) {
        self.state = State::Over;
        BEST.fetch_max(self.score, Ordering::Relaxed);
    }

    /// Advances the game by one tick.
    fn step(&mut self) {
        if self.state != State::Playing {
            return;
        }
        self.clock += self.interval_ms();
        self.smashed.clear();
        let clock = self.clock;

        // Timers: obstacles and the special food expire.
        self.obstacles.retain(|o| o.expire_at > clock);
        if self.special.as_ref().map_or(false, |s| s.expire_at <= clock) {
            self.special = None;
            self.next_special_at = clock + self.rng.range(SPECIAL_GAP_MS);
        }
        // An obstacle that arms on top of the snake would be unfair: drop it.
        let snake = &self.snake;
        self.obstacles
            .retain(|o| !(o.armed(clock) && o.cells.iter().any(|c| snake.contains(c))));

        if let Some(d) = self.queue.pop_front() {
            self.dir = d;
        }
        let (hx, hy) = self.snake[0];
        let (dx, dy) = self.dir.delta();
        let head = (hx + dx, hy + dy);

        if !Self::in_bounds(head) {
            return self.game_over();
        }

        // What the snake touches this tick: normally just the new head cell.
        // A wide snake is 3 cells thick along its whole length (as drawn), so it
        // touches everything within one cell of the new head or any segment.
        let wide = self.is_wide();
        let snake = &self.snake;
        let touches = |c: &(i32, i32)| {
            if wide {
                near(head, *c) || snake.iter().any(|&s| near(s, *c))
            } else {
                *c == head
            }
        };

        let hit: Vec<bool> = self
            .obstacles
            .iter()
            .map(|o| o.armed(clock) && o.cells.iter().any(&touches))
            .collect();
        let eating = touches(&self.food);
        let got_special = self.special.as_ref().map_or(false, |s| touches(&s.pos));

        // Obstacles: deadly when armed, unless we are wide, which smashes them.
        if hit.contains(&true) {
            if !wide {
                return self.game_over();
            }
            let n = hit.iter().filter(|&&h| h).count() as u32;
            let mut hit = hit.into_iter();
            let mut smashed = Vec::new();
            self.obstacles.retain(|o| {
                let h = hit.next().unwrap_or(false);
                if h {
                    smashed.extend_from_slice(&o.cells);
                }
                !h
            });
            self.score += SMASH_POINTS * n;
            self.smashed = smashed;
        }
        // The tail moves away this tick unless we are growing.
        let body = if eating { self.snake.len() } else { self.snake.len() - 1 };
        if self.snake.iter().take(body).any(|&c| c == head) {
            return self.game_over();
        }

        self.snake.push_front(head);

        if got_special {
            self.special = None;
            self.score += SPECIAL_POINTS;
            self.wide_until = clock + WIDE_MS;
            self.next_special_at = clock + WIDE_MS + self.rng.range(SPECIAL_GAP_MS);
        }

        if eating {
            self.score += 10;
            if !self.spawn_food() {
                BEST.fetch_max(self.score, Ordering::Relaxed);
                return self.game_over(); // board full — you beat the game
            }
        } else {
            self.snake.pop_back();
        }
        BEST.fetch_max(self.score, Ordering::Relaxed);

        // New obstacles once the score is high enough.
        if self.score >= OBSTACLE_SCORE && clock >= self.next_obstacle_at {
            if self.obstacles.len() < OB_MAX {
                self.spawn_obstacle();
            }
            self.next_obstacle_at = clock + self.rng.range(OB_GAP_MS);
        }
        // Special food now and then (not while already wide).
        if self.special.is_none() && !self.is_wide() && clock >= self.next_special_at {
            match self.random_free_cell() {
                Some(pos) => self.special = Some(Special { pos, expire_at: clock + SPECIAL_LIFE_MS }),
                None => self.next_special_at = clock + 1000,
            }
        }
    }

    /// Tick length in ms: one steady speed for the whole game.
    fn interval_ms(&self) -> u64 {
        if self.state == State::Playing {
            TICK_MS
        } else {
            100
        }
    }

    fn handle_command(&mut self, cmd: &str) {
        match (self.state, cmd) {
            (State::Ready, "S") => self.start(),
            (State::Over, "S") => self.start(),
            (State::Ready, c) => {
                if let Some(d) = Dir::from_code(c) {
                    self.start();
                    self.turn(d);
                }
            }
            (State::Playing, c) => {
                if let Some(d) = Dir::from_code(c) {
                    self.turn(d);
                }
            }
            _ => {}
        }
    }

    fn to_json(&self) -> String {
        let st = match self.state {
            State::Ready => "ready",
            State::Playing => "play",
            State::Over => "over",
        };
        let mut s = String::with_capacity(128 + self.snake.len() * 8);
        let _ = write!(s, "{{\"st\":\"{}\",\"s\":[", st);
        for (i, (x, y)) in self.snake.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            let _ = write!(s, "[{},{}]", x, y);
        }
        // Obstacles, one entry per cell: [x, y, armed 0/1, ms left]
        s.push_str("],\"o\":[");
        let mut first = true;
        for o in &self.obstacles {
            let armed = o.armed(self.clock) as u8;
            let left = o.expire_at.saturating_sub(self.clock);
            for &(x, y) in &o.cells {
                if !first {
                    s.push(',');
                }
                first = false;
                let _ = write!(s, "[{},{},{},{}]", x, y, armed, left);
            }
        }
        s.push_str("],\"sm\":[");
        for (i, (x, y)) in self.smashed.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            let _ = write!(s, "[{},{}]", x, y);
        }
        s.push_str("],\"sp\":");
        match &self.special {
            Some(sp) => {
                let _ = write!(s, "[{},{},{}]", sp.pos.0, sp.pos.1, sp.expire_at.saturating_sub(self.clock));
            }
            None => s.push_str("null"),
        }
        let _ = write!(
            s,
            ",\"wd\":{},\"wm\":{},\"ob\":{},\"f\":[{},{}],\"sc\":{},\"b\":{},\"t\":{},\"d\":\"{}\",\"nd\":\"{}\",\"w\":{},\"h\":{}}}",
            self.wide_until.saturating_sub(self.clock),
            WIDE_MS,
            (self.score >= OBSTACLE_SCORE) as u8,
            self.food.0,
            self.food.1,
            self.score,
            BEST.load(Ordering::Relaxed),
            self.interval_ms(),
            self.dir.code(),
            self.next_dir().code(),
            W,
            H
        );
        s
    }
}

// ─────────────────────── SHA-1 + Base64 (for WebSocket) ───────────────────────

#[cfg(not(target_arch = "wasm32"))]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18 & 63) as usize] as char);
        out.push(T[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn ws_accept_key(key: &str) -> String {
    base64(&sha1(format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", key.trim()).as_bytes()))
}

// ───────────────────────────── WebSocket framing ─────────────────────────────

#[cfg(not(target_arch = "wasm32"))]
fn send_frame(s: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let len = payload.len();
    let mut f = Vec::with_capacity(len + 10);
    f.push(0x80 | opcode);
    if len < 126 {
        f.push(len as u8);
    } else if len <= 0xFFFF {
        f.push(126);
        f.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        f.push(127);
        f.extend_from_slice(&(len as u64).to_be_bytes());
    }
    f.extend_from_slice(payload);
    s.write_all(&f)
}

/// Tries to parse one complete client frame from `buf`.
/// Returns (opcode, unmasked payload, bytes consumed).
#[cfg(not(target_arch = "wasm32"))]
fn parse_frame(buf: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    if buf.len() < 2 {
        return None;
    }
    let opcode = buf[0] & 0x0F;
    let masked = buf[1] & 0x80 != 0;
    let mut len = (buf[1] & 0x7F) as u64;
    let mut pos = 2usize;
    if len == 126 {
        if buf.len() < 4 {
            return None;
        }
        len = u16::from_be_bytes([buf[2], buf[3]]) as u64;
        pos = 4;
    } else if len == 127 {
        if buf.len() < 10 {
            return None;
        }
        let mut b = [0u8; 8];
        b.copy_from_slice(&buf[2..10]);
        len = u64::from_be_bytes(b);
        pos = 10;
    }
    if len > 64 * 1024 {
        // Nobody needs big frames to play snake: treat as close.
        return Some((0x8, Vec::new(), buf.len()));
    }
    let mask = if masked {
        if buf.len() < pos + 4 {
            return None;
        }
        let m = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        pos += 4;
        Some(m)
    } else {
        None
    };
    let end = pos + len as usize;
    if buf.len() < end {
        return None;
    }
    let mut payload = buf[pos..end].to_vec();
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Some((opcode, payload, end))
}

/// One player = one WebSocket = one game, ticking in this thread.
#[cfg(not(target_arch = "wasm32"))]
fn ws_session(mut stream: TcpStream, key: &str, mut inbuf: Vec<u8>) {
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        ws_accept_key(key)
    );
    if stream.write_all(resp.as_bytes()).is_err() {
        return;
    }

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let seed = nanos ^ CONN_ID.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut game = Game::new(seed);

    if send_frame(&mut stream, 0x1, game.to_json().as_bytes()).is_err() {
        return;
    }
    let mut next_tick = Instant::now() + Duration::from_millis(game.interval_ms());
    let mut tmp = [0u8; 1024];

    loop {
        let now = Instant::now();
        if now >= next_tick {
            game.step();
            if send_frame(&mut stream, 0x1, game.to_json().as_bytes()).is_err() {
                return;
            }
            next_tick = now + Duration::from_millis(game.interval_ms());
            continue;
        }

        let wait = (next_tick - now).max(Duration::from_millis(1));
        let _ = stream.set_read_timeout(Some(wait));
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => inbuf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(_) => return,
        }

        while let Some((opcode, payload, used)) = parse_frame(&inbuf) {
            inbuf.drain(..used);
            match opcode {
                0x8 => {
                    let _ = send_frame(&mut stream, 0x8, &[]);
                    return;
                }
                0x9 => {
                    if send_frame(&mut stream, 0xA, &payload).is_err() {
                        return;
                    }
                }
                0x1 => {
                    let before = game.state;
                    game.handle_command(String::from_utf8_lossy(&payload).trim());
                    if game.state != before {
                        // Started / restarted: show it now and give a full tick before moving.
                        if send_frame(&mut stream, 0x1, game.to_json().as_bytes()).is_err() {
                            return;
                        }
                        next_tick = Instant::now() + Duration::from_millis(game.interval_ms());
                    }
                }
                _ => {}
            }
        }
    }
}

// ───────────────────────────── HTTP ─────────────────────────────

#[cfg(not(target_arch = "wasm32"))]
fn handle(mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if buf.len() > 32 * 1024 {
            return;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let leftover = buf[head_end..].to_vec();
    let mut lines = head.lines();
    let path = lines.next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();

    let mut ws_key = None;
    let mut upgrade = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "upgrade" && v.eq_ignore_ascii_case("websocket") {
                upgrade = true;
            } else if k == "sec-websocket-key" {
                ws_key = Some(v.to_string());
            }
        }
    }

    if upgrade {
        if let Some(key) = ws_key {
            return ws_session(stream, &key, leftover);
        }
    }

    let (status, ctype, body) = match path.as_str() {
        "/" | "/index.html" => ("200 OK", "text/html; charset=utf-8", PAGE),
        _ => ("404 Not Found", "text/plain; charset=utf-8", "Not found"),
    };
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        status,
        ctype,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

#[cfg(not(target_arch = "wasm32"))]
fn open_browser(url: &str) {
    if std::env::var_os("SNAKE_NO_BROWSER").is_some() {
        return;
    }
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    if r.is_err() {
        println!("  (Could not open a browser automatically - open the URL yourself.)");
    }
}

/// Writes a self-contained index.html: the page with the game's wasm embedded as base64.
#[cfg(not(target_arch = "wasm32"))]
fn build_web(wasm_path: &str, out_path: &str) -> std::io::Result<()> {
    let wasm = std::fs::read(wasm_path)?;
    let inject = format!("<script>window.SNAKE_WASM=\"{}\";</script>\n<script>", base64(&wasm));
    std::fs::write(out_path, PAGE.replacen("<script>", &inject, 1))
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--build-web") {
        let wasm = args.get(2).map(|s| s.as_str()).unwrap_or("snake.wasm");
        let out = args.get(3).map(|s| s.as_str()).unwrap_or("index.html");
        match build_web(wasm, out) {
            Ok(()) => println!("Wrote {} (embedded {})", out, wasm),
            Err(e) => {
                eprintln!("Could not build the web page: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }

    let mut bound = None;
    for port in 8080..8100u16 {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
            bound = Some((l, port));
            break;
        }
    }
    let (listener, port) = bound.expect("No free port between 8080 and 8099");
    let url = format!("http://127.0.0.1:{}", port);

    println!();
    println!("  THE SNAKE");
    println!("  ---------");
    println!("  Play at:  {}", url);
    println!("  Press Ctrl+C to quit.");
    println!();
    open_browser(&url);

    for stream in listener.incoming().flatten() {
        thread::spawn(move || handle(stream));
    }
}

// ───────────────────────────── WebAssembly API ─────────────────────────────
// Used by the static web build: the page calls these instead of talking to a server.

#[cfg(target_arch = "wasm32")]
mod web {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static GAME: RefCell<Option<Game>> = RefCell::new(None);
        static OUT: RefCell<String> = RefCell::new(String::new());
    }

    fn with<R, F: FnOnce(&mut Game) -> R>(f: F) -> R {
        GAME.with(|g| {
            let mut g = g.borrow_mut();
            f(g.get_or_insert_with(|| Game::new(1)))
        })
    }

    /// Starts a new session with a random seed and the player's saved best score.
    #[no_mangle]
    pub extern "C" fn snake_init(seed_lo: u32, seed_hi: u32, best: u32) {
        BEST.store(best, Ordering::Relaxed);
        let seed = ((seed_hi as u64) << 32) | seed_lo as u64;
        GAME.with(|g| *g.borrow_mut() = Some(Game::new(seed)));
    }

    /// Sends a key ('U','D','L','R' or 'S' as a char code). Returns 1 if the game state changed.
    #[no_mangle]
    pub extern "C" fn snake_cmd(code: u32) -> u32 {
        with(|g| {
            let before = g.state;
            if let Some(c) = std::char::from_u32(code) {
                g.handle_command(&c.to_string());
            }
            (g.state != before) as u32
        })
    }

    #[no_mangle]
    pub extern "C" fn snake_step() {
        with(|g| g.step())
    }

    #[no_mangle]
    pub extern "C" fn snake_interval() -> u32 {
        with(|g| g.interval_ms() as u32)
    }

    /// Serializes the state; read `snake_state_len()` bytes of UTF-8 JSON at the returned pointer.
    #[no_mangle]
    pub extern "C" fn snake_state() -> *const u8 {
        let json = with(|g| g.to_json());
        OUT.with(|o| {
            *o.borrow_mut() = json;
            o.borrow().as_ptr()
        })
    }

    #[no_mangle]
    pub extern "C" fn snake_state_len() -> u32 {
        OUT.with(|o| o.borrow().len() as u32)
    }
}

// ───────────────────────────── Page (render only) ─────────────────────────────

#[cfg(not(target_arch = "wasm32"))]
const PAGE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>The Snake</title>
<style>
  :root{
    --bg:#07040d; --panel:rgba(28,14,48,.62); --line:rgba(168,85,247,.28);
    --violet:#a855f7; --deep:#6d28d9; --pink:#e879f9; --text:#f3e8ff; --muted:#a78bfa;
    --board:520px;
  }
  *{box-sizing:border-box;margin:0;padding:0}
  html,body{height:100%}
  body{
    background:
      radial-gradient(900px 600px at 50% -10%, rgba(124,58,237,.35), transparent 60%),
      radial-gradient(700px 500px at 100% 110%, rgba(192,38,211,.18), transparent 60%),
      var(--bg);
    color:var(--text);
    font-family:system-ui,-apple-system,"Segoe UI",Roboto,"Hiragino Sans","Yu Gothic UI",Meiryo,sans-serif;
    display:flex;align-items:center;justify-content:center;overflow:hidden;
    -webkit-font-smoothing:antialiased;
  }
  .app{display:flex;flex-direction:column;align-items:center;gap:16px}
  header{display:flex;align-items:flex-end;justify-content:space-between;width:var(--board);gap:12px}
  .brand{font-weight:900;font-size:24px;letter-spacing:.06em;line-height:1;
    background:linear-gradient(90deg,#d8b4fe,#e879f9 60%,#a855f7);-webkit-background-clip:text;background-clip:text;color:transparent;
    filter:drop-shadow(0 0 14px rgba(168,85,247,.45))}
  .lang{display:inline-flex;margin-top:10px;padding:3px;gap:2px;border-radius:999px;background:var(--panel);border:1px solid var(--line)}
  .lang button{appearance:none;border:0;background:transparent;color:var(--muted);font-family:inherit;font-weight:700;font-size:11px;
    letter-spacing:.06em;padding:5px 11px;border-radius:999px;cursor:pointer;transition:background .2s,color .2s}
  .lang button:hover{color:var(--text)}
  .lang button.active{background:linear-gradient(135deg,#a855f7,#7c3aed);color:#fff;box-shadow:0 0 14px rgba(168,85,247,.5)}
  .stats{display:flex;gap:10px}
  .stat{background:var(--panel);border:1px solid var(--line);backdrop-filter:blur(14px);-webkit-backdrop-filter:blur(14px);
    border-radius:14px;padding:8px 16px;min-width:92px;text-align:right;box-shadow:0 8px 30px rgba(0,0,0,.35)}
  .stat span{display:block;font-size:10px;letter-spacing:.2em;color:var(--muted);text-transform:uppercase}
  .stat b{display:inline-block;font-size:24px;font-weight:800;font-variant-numeric:tabular-nums;transition:transform .15s}
  .stat b.bump{transform:scale(1.25);color:#f5d0fe}
  .board{position:relative;padding:8px;border-radius:22px;
    background:linear-gradient(150deg,rgba(192,132,252,.55),rgba(76,29,149,.18) 38%,rgba(17,8,32,.6) 62%,rgba(232,121,249,.45));
    box-shadow:0 0 80px rgba(124,58,237,.28),0 30px 80px rgba(0,0,0,.55)}
  canvas{display:block;border-radius:15px;background:#0a0514}
  .board{touch-action:none;-webkit-user-select:none;user-select:none}
  .card{max-width:calc(100% - 24px)}
  .overlay{position:absolute;inset:8px;border-radius:15px;display:flex;align-items:center;justify-content:center;
    background:rgba(8,4,16,.58);backdrop-filter:blur(5px);-webkit-backdrop-filter:blur(5px);transition:opacity .3s ease}
  .overlay.hidden{opacity:0;pointer-events:none}
  .card{text-align:center;padding:30px 38px;border-radius:20px;background:var(--panel);border:1px solid var(--line);
    box-shadow:0 24px 70px rgba(0,0,0,.55);transform:translateY(0) scale(1);transition:transform .3s ease}
  .overlay.hidden .card{transform:translateY(10px) scale(.97)}
  .card h1{font-size:38px;font-weight:900;letter-spacing:.04em;
    background:linear-gradient(90deg,#f0abfc,#c084fc);-webkit-background-clip:text;background-clip:text;color:transparent}
  .card .big{font-size:56px;font-weight:900;margin:8px 0 0;font-variant-numeric:tabular-nums;color:#fff;
    text-shadow:0 0 24px rgba(232,121,249,.6)}
  .card p{color:var(--muted);margin:10px 0 22px;font-size:15px}
  .badge{display:inline-block;margin-top:8px;padding:4px 12px;border-radius:999px;font-size:12px;font-weight:700;letter-spacing:.1em;
    background:linear-gradient(90deg,#c026d3,#7c3aed);color:#fff;box-shadow:0 0 20px rgba(192,38,211,.5)}
  .btn{appearance:none;border:0;cursor:pointer;font:inherit;font-weight:800;font-size:15px;letter-spacing:.06em;color:#fff;
    padding:12px 28px;border-radius:12px;background:linear-gradient(135deg,#a855f7,#7c3aed 55%,#c026d3);
    box-shadow:0 10px 30px rgba(124,58,237,.45),inset 0 1px 0 rgba(255,255,255,.25);transition:transform .12s,box-shadow .2s}
  .btn:hover{transform:translateY(-2px);box-shadow:0 14px 36px rgba(168,85,247,.6),inset 0 1px 0 rgba(255,255,255,.25)}
  .btn:active{transform:translateY(0)}
  .hint{margin-top:16px;font-size:12px;color:var(--muted)}
  .name{display:block;margin:0 auto 18px;max-width:260px;text-align:left}
  .name span{display:block;font-size:11px;font-weight:700;letter-spacing:.14em;text-transform:uppercase;color:var(--muted);margin:0 0 6px 2px}
  .name input{width:100%;font:inherit;font-size:17px;font-weight:700;color:var(--text);padding:10px 14px;border-radius:12px;outline:none;
    background:rgba(255,255,255,.05);border:1px solid rgba(168,85,247,.45);-webkit-user-select:text;user-select:text;transition:border-color .2s,box-shadow .2s}
  .name input::placeholder{color:rgba(167,139,250,.55);font-weight:500}
  .name input:focus{border-color:#c084fc;box-shadow:0 0 0 3px rgba(168,85,247,.25)}
  .name.need input{animation:need .4s ease;border-color:#fb7185}
  @keyframes need{25%{transform:translateX(-6px)}50%{transform:translateX(6px)}75%{transform:translateX(-3px)}}
  .btn:disabled{opacity:.45;cursor:not-allowed;transform:none;box-shadow:none}
  .who{margin-top:6px;font-size:16px;font-weight:800;color:#e9d5ff;word-break:break-all}
  .link{appearance:none;border:0;background:none;color:var(--muted);font:inherit;font-size:13px;margin-top:14px;cursor:pointer;text-decoration:underline;text-underline-offset:3px}
  .link:hover{color:var(--text)}
  kbd{display:inline-block;min-width:24px;padding:2px 7px;margin:0 2px;border-radius:6px;font:700 12px/1.4 ui-monospace,Consolas,monospace;
    color:var(--text);background:rgba(255,255,255,.06);border:1px solid rgba(168,85,247,.35);box-shadow:0 2px 0 rgba(168,85,247,.25)}
  footer{font-size:12px;color:var(--muted);opacity:.75}
  footer kbd{font-size:11px}
  .legend{display:flex;flex-direction:column;gap:9px;text-align:left;margin:0 auto 24px;max-width:360px;font-size:13px;color:var(--muted)}
  .legend div{display:flex;align-items:center;gap:10px}
  .ico{flex:none;width:16px;height:16px}
  .ico.hex{clip-path:polygon(25% 6%,75% 6%,100% 50%,75% 94%,25% 94%,0 50%)}
  .ico.food{background:linear-gradient(135deg,#fdf4ff,#e879f9 50%,#c026d3)}
  .ico.special{background:linear-gradient(135deg,#ecfeff,#22d3ee 50%,#0891b2);box-shadow:0 0 10px #22d3ee}
  .ico.block{border-radius:4px;background:#2a0a1a;border:2px solid #fb7185;box-shadow:0 0 10px rgba(251,113,133,.6)}
  .power{position:absolute;left:50%;top:18px;transform:translate(-50%,-6px);display:flex;align-items:center;gap:10px;
    padding:6px 12px;border-radius:999px;background:rgba(8,20,30,.72);border:1px solid rgba(34,211,238,.45);
    box-shadow:0 0 22px rgba(34,211,238,.35);backdrop-filter:blur(8px);-webkit-backdrop-filter:blur(8px);
    opacity:0;pointer-events:none;transition:opacity .25s,transform .25s}
  .power.on{opacity:1;transform:translate(-50%,0)}
  .power.ending{animation:blink .4s steps(2) infinite}
  .power span{font-size:11px;font-weight:800;letter-spacing:.14em;color:#a5f3fc;white-space:nowrap}
  .power .bar{width:110px;height:6px;border-radius:999px;background:rgba(34,211,238,.15);overflow:hidden}
  .power .fill{height:100%;width:100%;border-radius:999px;background:linear-gradient(90deg,#22d3ee,#a5f3fc);box-shadow:0 0 10px #22d3ee}
  @keyframes blink{50%{opacity:.35}}
  .toast{position:absolute;left:50%;top:40%;transform:translate(-50%,-50%) scale(.9);pointer-events:none;white-space:nowrap;
    font-size:26px;font-weight:900;letter-spacing:.06em;color:#fecdd3;text-shadow:0 0 18px rgba(244,63,94,.9),0 0 40px rgba(244,63,94,.5);opacity:0}
  .toast.show{animation:toast 2.2s ease forwards}
  .toast.cyan{color:#cffafe;text-shadow:0 0 18px rgba(34,211,238,.9),0 0 40px rgba(34,211,238,.5)}
  @keyframes toast{0%{opacity:0;transform:translate(-50%,-50%) scale(.8)}12%{opacity:1;transform:translate(-50%,-50%) scale(1.05)}
    25%{transform:translate(-50%,-50%) scale(1)}75%{opacity:1}100%{opacity:0;transform:translate(-50%,-62%) scale(1)}}
  @media (max-width:520px){
    .app{gap:12px}
    .brand{font-size:19px}
    .lang{margin-top:7px}
    .lang button{padding:4px 9px;font-size:10px}
    .stats{gap:6px}
    .stat{min-width:0;padding:6px 10px;border-radius:12px}
    .stat b{font-size:18px}
    .card{padding:18px 16px}
    .card h1{font-size:26px}
    .card .big{font-size:42px}
    .card p{font-size:13px;margin:8px 0 14px}
    .legend{font-size:11.5px;gap:6px;margin-bottom:14px}
    .btn{padding:10px 22px;font-size:14px}
    .name{margin-bottom:12px}
    .name input{font-size:16px;padding:8px 12px}
    .power{top:14px}
    .toast{font-size:19px}
  }
</style>
</head>
<body>
<div class="app">
  <header>
    <div>
      <div class="brand">THE SNAKE</div>
      <div class="lang" id="lang"><button data-lang="en">EN</button><button data-lang="ja">日本語</button></div>
    </div>
    <div class="stats">
      <div class="stat"><span data-i18n="score">Score</span><b id="score">0</b></div>
      <div class="stat"><span data-i18n="best">Best</span><b id="best">0</b></div>
    </div>
  </header>
  <div class="board">
    <canvas id="c"></canvas>
    <div class="power" id="power"><span data-i18n="wide"></span><div class="bar"><div class="fill" id="powerFill"></div></div></div>
    <div class="toast" id="toast"></div>
    <div class="overlay" id="overlay"><div class="card" id="card"></div></div>
  </div>
  <footer data-i18n="footer"></footer>
</div>

<script>
(() => {
  const canvas = document.getElementById('c');
  const ctx = canvas.getContext('2d');
  const overlay = document.getElementById('overlay');
  const card = document.getElementById('card');
  const scoreEl = document.getElementById('score');
  const bestEl = document.getElementById('best');

  let N = 24, M = 24, cell = 20, dpr = 1;
  let st = 'connecting', score = 0, best = 0, food = null, dir = 'R', nd = 'R', tick = 120;
  let cur = null, lastAt = 0, headOff = [0, 0], lastFrameT = 0;
  let particles = [], floaters = [], shake = 0;
  let ws = null, overlayKind = 'connecting';
  let obstacles = [], special = null, wideMs = 0, wideMax = 10000, obOn = 0, wf = 1, msgAt = 0;
  const powerEl = document.getElementById('power');
  const powerFill = document.getElementById('powerFill');
  const toastEl = document.getElementById('toast');

  function toast(text, cyan) {
    toastEl.textContent = text;
    toastEl.classList.toggle('cyan', !!cyan);
    toastEl.classList.remove('show'); void toastEl.offsetWidth; toastEl.classList.add('show');
  }

  const WEB = !!window.SNAKE_WASM;   // static build: the Rust engine runs in this page
  const TOUCH = !!(window.matchMedia && window.matchMedia('(pointer: coarse)').matches);
  const DV = { U: [0, -1], D: [0, 1], L: [-1, 0], R: [1, 0] };
  const OPP = { U: 'D', D: 'U', L: 'R', R: 'L' };

  // ── language ──
  const ARROWS = '<kbd>↑</kbd><kbd>↓</kbd><kbd>←</kbd><kbd>→</kbd>';
  const I18N = {
    en: {
      score: 'Score', best: 'Best',
      readyText: 'Eat as much as you can. Don\'t hit the walls or yourself.',
      start: 'Start Game',
      pressStart: 'Press ' + ARROWS + ' or <kbd>Space</kbd> to start',
      gameOver: 'GAME OVER', newBest: 'NEW BEST!', bestScore: 'Best score: ',
      restart: '↻ Restart', orPress: 'or press <kbd>Space</kbd> / <kbd>Enter</kbd>',
      connecting: 'CONNECTING…', connectingText: 'Connecting to the Rust server',
      down: 'DISCONNECTED', downText: 'Rust server not found. Run <kbd>main.exe</kbd> and wait a moment.<br>(Reconnects automatically)',
      footer: 'Move with ' + ARROWS + ' · Start / Restart <kbd>Space</kbd> / <kbd>Enter</kbd>',
      footerTouch: 'Swipe on the board to move',
      pressStartTouch: 'Swipe on the board to steer',
      loading: 'LOADING…', loadingText: 'Starting the Rust engine (WebAssembly)',
      failText: 'This browser could not start the game (WebAssembly is required).',
      lgFood: 'Food: +10 and grow longer',
      lgSpecial: 'Power food: +30, grow 3 cells wide for 10 s',
      lgBlock: 'From 200 points obstacles appear and vanish. Hitting one is fatal, unless you are wide: then it breaks (+20)',
      wide: 'WIDE', obstacles: '⚠ OBSTACLES INCOMING', wideToast: 'WIDE MODE!', smash: '+20',
      nameLabel: 'Name your snake', namePh: 'Type a name to play', changeName: '✎ Change name'
    },
    ja: {
      score: 'スコア', best: 'ベスト',
      readyText: 'できるだけたくさん食べよう。壁や自分の体にぶつからないように！',
      start: 'ゲームスタート',
      pressStart: ARROWS + ' または <kbd>Space</kbd> でスタート',
      gameOver: 'ゲームオーバー', newBest: 'ベスト更新！', bestScore: 'ベストスコア：',
      restart: '↻ リスタート', orPress: 'または <kbd>Space</kbd> / <kbd>Enter</kbd> を押す',
      connecting: '接続中…', connectingText: 'Rust サーバーに接続しています',
      down: '接続が切れました', downText: 'Rust サーバーが見つかりません。<kbd>main.exe</kbd> を起動して少しお待ちください。<br>（自動的に再接続します）',
      footer: ARROWS + ' で移動 · スタート / リスタート <kbd>Space</kbd> / <kbd>Enter</kbd>',
      footerTouch: '盤面をスワイプして移動',
      pressStartTouch: '盤面をスワイプして操作',
      loading: '読み込み中…', loadingText: 'Rust エンジン（WebAssembly）を起動しています',
      failText: 'このブラウザではゲームを起動できません（WebAssembly が必要です）。',
      lgFood: 'エサ：+10、体が長くなる',
      lgSpecial: 'パワーフード：+30、10 秒間 体の幅が 3 マスに',
      lgBlock: '200 点から障害物が出たり消えたりする。ぶつかるとアウト。ただし幅が広い間は壊せる（+20）',
      wide: 'ワイド', obstacles: '⚠ 障害物出現！', wideToast: 'ワイドモード！', smash: '+20',
      nameLabel: 'ヘビに名前をつけよう', namePh: '名前を入れるとプレイできます', changeName: '✎ 名前を変更'
    }
  };
  let lang = 'en';
  try { lang = localStorage.getItem('snake-lang') === 'ja' ? 'ja' : 'en'; } catch (e) {}
  const T = (k) => I18N[lang][k];

  // ── snake name (required before playing) ──
  const NAME_MAX = 16;
  const cleanName = (v) => Array.from((v || '').replace(/\s+/g, ' ').trim()).slice(0, NAME_MAX).join('');
  let playerName = '';
  try { playerName = cleanName(localStorage.getItem('snake-name')); } catch (e) {}
  const esc = (v) => v.replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

  function applyLang() {
    document.documentElement.lang = lang;
    document.querySelectorAll('[data-i18n]').forEach(el => { el.innerHTML = T(el.dataset.i18n); });
    document.querySelectorAll('#lang button').forEach(b => b.classList.toggle('active', b.dataset.lang === lang));
    if (!overlay.classList.contains('hidden')) showOverlay(overlayKind);
  }
  document.querySelectorAll('#lang button').forEach(b => {
    b.onclick = () => {
      lang = b.dataset.lang;
      try { localStorage.setItem('snake-lang', lang); } catch (e) {}
      applyLang(); b.blur();
    };
  });

  // ── layout ──
  function resize() {
    dpr = Math.min(window.devicePixelRatio || 1, 2);
    const avail = Math.min(window.innerWidth - 40, window.innerHeight - 150);
    cell = Math.max(12, Math.min(30, Math.floor(avail / Math.max(N, M))));
    const w = cell * N, h = cell * M;
    canvas.style.width = w + 'px'; canvas.style.height = h + 'px';
    canvas.width = w * dpr; canvas.height = h * dpr;
    document.documentElement.style.setProperty('--board', (w + 16) + 'px');
  }
  window.addEventListener('resize', resize);
  resize();

  // ── overlay ──
  function showOverlay(kind) {
    overlayKind = kind;
    if (kind === 'ready') {
      card.innerHTML = '<h1>THE SNAKE</h1><p>' + T('readyText') + '</p>' +
        '<div class="legend">' +
        '<div><i class="ico hex food"></i>' + T('lgFood') + '</div>' +
        '<div><i class="ico hex special"></i>' + T('lgSpecial') + '</div>' +
        '<div><i class="ico block"></i>' + T('lgBlock') + '</div></div>' +
        nameField() +
        '<button class="btn" id="go">' + T('start') + '</button>' +
        '<div class="hint">' + T(TOUCH ? 'pressStartTouch' : 'pressStart') + '</div>';
    } else if (kind === 'rename') {
      card.innerHTML = '<h1>THE SNAKE</h1><div style="height:18px"></div>' + nameField() +
        '<button class="btn" id="go">' + T('restart') + '</button>';
    } else if (kind === 'over') {
      const record = score > 0 && score >= best;
      card.innerHTML = '<h1>' + T('gameOver') + '</h1>' +
        (playerName ? '<div class="who">🐍 ' + esc(playerName) + '</div>' : '') +
        '<div class="big">' + score + '</div>' +
        (record ? '<div class="badge">' + T('newBest') + '</div>' : '') +
        '<p>' + T('bestScore') + best + '</p>' +
        '<button class="btn" id="go">' + T('restart') + '</button>' +
        (TOUCH ? '' : '<div class="hint">' + T('orPress') + '</div>') +
        '<div><button class="link" id="rename">' + T('changeName') + '</button></div>';
    } else if (kind === 'connecting') {
      card.innerHTML = WEB
        ? '<h1>' + T('loading') + '</h1><p>' + T('loadingText') + '</p>'
        : '<h1>' + T('connecting') + '</h1><p>' + T('connectingText') + '</p>';
    } else {
      card.innerHTML = '<h1>' + T('down') + '</h1><p>' + T(WEB ? 'failText' : 'downText') + '</p>';
    }
    const go = document.getElementById('go');
    if (go) go.onclick = () => { send('S'); go.blur(); };
    const rn = document.getElementById('rename');
    if (rn) rn.onclick = () => { showOverlay('rename'); focusName(true); };
    const inp = document.getElementById('nm');
    if (inp) {
      if (go) go.disabled = !playerName;
      inp.oninput = () => {
        playerName = cleanName(inp.value);
        try { localStorage.setItem('snake-name', playerName); } catch (e) {}
        if (go) go.disabled = !playerName;
        inp.parentNode.classList.remove('need');
      };
      inp.onblur = () => { inp.value = playerName; };
      // Typing a name must not steer the snake: keep keys inside the field.
      inp.onkeydown = (e) => {
        e.stopPropagation();
        if (e.key === 'Enter') { e.preventDefault(); inp.blur(); send('S'); }
      };
      if (!playerName && !TOUCH) setTimeout(() => inp.focus(), 50);
    }
    overlay.classList.remove('hidden');
  }

  function nameField() {
    return '<label class="name"><span>' + T('nameLabel') + '</span>' +
      '<input id="nm" maxlength="' + NAME_MAX + '" autocomplete="off" spellcheck="false" enterkeyhint="go" placeholder="' +
      esc(T('namePh')) + '" value="' + esc(playerName) + '"></label>';
  }

  // Points at the name field (shakes it if the name is missing).
  function focusName(select) {
    const inp = document.getElementById('nm');
    if (!inp) return;
    inp.focus();
    if (select) inp.select();
    if (!playerName) {
      const box = inp.parentNode;
      box.classList.remove('need'); void box.offsetWidth; box.classList.add('need');
    }
  }
  function hideOverlay() { overlay.classList.add('hidden'); }

  function bump(el) { el.classList.add('bump'); setTimeout(() => el.classList.remove('bump'), 150); }

  // ── network ──
  // Two engines, same Rust game: WebAssembly in this page (static hosting), or a local Rust server.
  let sendImpl = (m) => { if (ws && ws.readyState === 1) ws.send(m); };
  // Starting (from the menu or game over) needs a name first.
  function send(m) {
    if (st !== 'play' && !playerName) {
      if (overlayKind === 'over') showOverlay('rename');
      focusName();
      return;
    }
    sendImpl(m);
  }

  function startWasm() {
    const bytes = Uint8Array.from(atob(window.SNAKE_WASM), c => c.charCodeAt(0));
    WebAssembly.instantiate(bytes, {}).then(({ instance }) => {
      const x = instance.exports, dec = new TextDecoder();
      let saved = 0;
      try { saved = parseInt(localStorage.getItem('snake-best') || '0', 10) || 0; } catch (e) {}
      x.snake_init((Math.random() * 4294967296) >>> 0, (Math.random() * 4294967296) >>> 0, saved);
      const emit = () => {
        const m = JSON.parse(dec.decode(new Uint8Array(x.memory.buffer, x.snake_state(), x.snake_state_len())));
        if (m.b > saved) { saved = m.b; try { localStorage.setItem('snake-best', String(saved)); } catch (e) {} }
        onState(m);
      };
      let timer = null;
      const schedule = () => {
        clearTimeout(timer);
        if (document.hidden) return;   // pause while the tab is in the background
        timer = setTimeout(() => { x.snake_step(); emit(); schedule(); }, x.snake_interval());
      };
      sendImpl = (m) => { if (x.snake_cmd(m.charCodeAt(0))) { emit(); schedule(); } };
      document.addEventListener('visibilitychange', schedule);
      emit(); schedule();
    }).catch(() => { st = 'down'; showOverlay('down'); });
  }

  function connect() {
    ws = new WebSocket('ws://' + location.host + '/ws');
    ws.onmessage = (e) => onState(JSON.parse(e.data));
    ws.onclose = () => {
      if (st !== 'down') { st = 'down'; showOverlay('down'); }
      setTimeout(connect, 1500);
    };
  }

  function onState(m) {
    const now = performance.now();
    if (m.w !== N || m.h !== M) { N = m.w; M = m.h; resize(); }
    const s = m.s;
    const moved = !cur || cur[0][0] !== s[0][0] || cur[0][1] !== s[0][1];
    if (moved || m.st !== st) lastAt = now;   // a new tick: start moving toward the next cell
    if (m.st !== st) headOff = [0, 0];
    cur = s; tick = m.t; dir = m.d; nd = m.nd || m.d;

    msgAt = now;
    if (st === 'play' && m.st === 'play') {
      if (food && (m.f[0] !== food[0] || m.f[1] !== food[1])) {
        burst(food[0], food[1], 280);
        floaters.push({ x: food[0], y: food[1], life: 1, text: '+10', color: '245,208,254' });
      }
      if (special && !m.sp && m.wd > wideMs) {
        burst(special[0], special[1], 185, 34);
        floaters.push({ x: special[0], y: special[1], life: 1, text: '+30', color: '165,243,252' });
        toast(T('wideToast'), true);
      }
      if (m.sm.length) {
        for (const c of m.sm) burst(c[0], c[1], 340, 12);
        floaters.push({ x: m.sm[0][0], y: m.sm[0][1], life: 1, text: T('smash'), color: '254,205,211' });
        shake = Math.max(shake, 7);
      }
      if (m.sc > score) bump(scoreEl);
      if (m.ob && !obOn) toast(T('obstacles'));
    }
    if (st === 'play' && m.st === 'over') shake = 14;
    obstacles = m.o; special = m.sp; wideMs = m.wd; wideMax = m.wm; obOn = m.ob;
    powerEl.classList.toggle('on', m.wd > 0 && m.st === 'play');
    powerEl.classList.toggle('ending', m.wd > 0 && m.wd < 2000);

    food = m.f;
    if (m.b > best) bump(bestEl);
    score = m.sc; best = m.b;
    scoreEl.textContent = score; bestEl.textContent = best;

    if (m.st !== st) {
      if (m.st === 'play') hideOverlay();
      else if (m.st === 'over') setTimeout(() => { if (st === 'over') showOverlay('over'); }, 380);
      else showOverlay(m.st);
    }
    st = m.st;
  }

  // ── input ──
  const KEYS = { ArrowUp: 'U', ArrowDown: 'D', ArrowLeft: 'L', ArrowRight: 'R',
                 w: 'U', s: 'D', a: 'L', d: 'R', W: 'U', S: 'D', A: 'L', D: 'R' };
  function press(k) {
    send(k);
    // Predict the turn locally so the head reacts at once (the game confirms on its next tick).
    if (st === 'play' && cur && nd === dir && k !== dir && k !== OPP[dir]) {
      const before = rawPoints()[0];
      nd = k;
      const after = rawPoints()[0];
      headOff = [headOff[0] + before[0] - after[0], headOff[1] + before[1] - after[1]];
    }
  }

  window.addEventListener('keydown', (e) => {
    const k = KEYS[e.key];
    if (k) {
      e.preventDefault();
      if (e.repeat && k === nd) return;
      press(k);
      return;
    }
    if (e.key === ' ' || e.key === 'Enter') {
      e.preventDefault();
      if (st === 'ready' || st === 'over') send('S');
    }
  });

  // Touch: swipe on the board to turn (fires mid-swipe, so you can chain turns without lifting).
  const boardEl = document.querySelector('.board');
  let touchFrom = null;
  if (boardEl) {
    boardEl.addEventListener('touchstart', (e) => {
      const t = e.changedTouches[0]; touchFrom = [t.clientX, t.clientY];
    }, { passive: true });
    boardEl.addEventListener('touchmove', (e) => {
      if (st === 'play') e.preventDefault();
      if (!touchFrom) return;
      const t = e.changedTouches[0], dx = t.clientX - touchFrom[0], dy = t.clientY - touchFrom[1];
      if (Math.max(Math.abs(dx), Math.abs(dy)) < 18) return;
      press(Math.abs(dx) > Math.abs(dy) ? (dx > 0 ? 'R' : 'L') : (dy > 0 ? 'D' : 'U'));
      touchFrom = [t.clientX, t.clientY];
    }, { passive: false });
    boardEl.addEventListener('touchend', () => { touchFrom = null; }, { passive: true });
  }

  // ── effects ──
  function burst(x, y, hue, count) {
    hue = hue === undefined ? 280 : hue;
    for (let i = 0; i < (count || 22); i++) {
      const a = Math.random() * Math.PI * 2, v = 1.5 + Math.random() * 4;
      particles.push({ x: (x + .5) * cell, y: (y + .5) * cell, vx: Math.cos(a) * v, vy: Math.sin(a) * v,
                       life: 1, r: 1.5 + Math.random() * 2.5, hue: hue + Math.random() * 40 });
    }
  }

  // ── rendering ──
  const HEAD = [233, 213, 255], MID = [168, 85, 247], TAIL = [76, 29, 149];
  const WIDE_WF = 3 / .78;   // body line .78 cell thick × this = 3 cells
  function mix(a, b, t) { return [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]; }
  function segColor(i, n) {
    const t = n <= 1 ? 0 : i / (n - 1);
    const c = t < .35 ? mix(HEAD, MID, t / .35) : mix(MID, TAIL, (t - .35) / .65);
    return 'rgb(' + (c[0] | 0) + ',' + (c[1] | 0) + ',' + (c[2] | 0) + ')';
  }

  // Where the snake will be after the next tick, if it survives (same rules as the Rust side).
  function predictNext() {
    if (st !== 'play' || !cur) return null;
    const d = DV[nd], h = cur[0], nh = [h[0] + d[0], h[1] + d[1]];
    if (nh[0] < 0 || nh[1] < 0 || nh[0] >= N || nh[1] >= M) return null;
    const wide = wideMs > tick;
    const near = (a, c) => Math.abs(a[0] - c[0]) <= 1 && Math.abs(a[1] - c[1]) <= 1;
    const touches = (c) => wide ? near(nh, c) || cur.some(s => near(s, c)) : nh[0] === c[0] && nh[1] === c[1];
    if (!wide && obstacles.some(o => o[2] === 1 && o[3] > tick && o[0] === nh[0] && o[1] === nh[1])) return null;
    const eat = food && touches(food);
    const body = eat ? cur : cur.slice(0, -1);
    if (body.some(c => c[0] === nh[0] && c[1] === nh[1])) return null;
    return [nh].concat(body);
  }

  // Server state is drawn at once, then glides toward the predicted next cell,
  // so the picture is never a tick behind the game.
  function rawPoints() {
    const next = predictNext();
    if (!next) return cur.map(c => [(c[0] + .5) * cell, (c[1] + .5) * cell]);
    const p = Math.min(1, (performance.now() - lastAt) / tick);
    return next.map((b, i) => {
      const a = cur[i] || cur[cur.length - 1];
      return [(a[0] + (b[0] - a[0]) * p + .5) * cell, (a[1] + (b[1] - a[1]) * p + .5) * cell];
    });
  }

  function points(dt) {
    const pts = rawPoints();
    // A quick turn can move the head target sideways; ease that jump out in a few frames.
    const k = Math.exp(-dt / 28);
    headOff = [headOff[0] * k, headOff[1] * k];
    if (Math.abs(headOff[0]) + Math.abs(headOff[1]) < .2) headOff = [0, 0];
    pts[0] = [pts[0][0] + headOff[0], pts[0][1] + headOff[1]];
    return pts;
  }

  function drawGrid(w, h) {
    ctx.fillStyle = '#0a0514'; ctx.fillRect(0, 0, w, h);
    for (let y = 0; y < M; y++) for (let x = 0; x < N; x++) {
      if ((x + y) & 1) { ctx.fillStyle = 'rgba(139,92,246,.035)'; ctx.fillRect(x * cell, y * cell, cell, cell); }
    }
    ctx.fillStyle = 'rgba(192,132,252,.16)';
    for (let y = 1; y < M; y++) for (let x = 1; x < N; x++) ctx.fillRect(x * cell - .75, y * cell - .75, 1.5, 1.5);
    const g = ctx.createRadialGradient(w / 2, h / 2, Math.min(w, h) * .2, w / 2, h / 2, Math.max(w, h) * .75);
    g.addColorStop(0, 'rgba(0,0,0,0)'); g.addColorStop(1, 'rgba(0,0,0,.55)');
    ctx.fillStyle = g; ctx.fillRect(0, 0, w, h);
  }

  function drawFood(t) {
    if (!food) return;
    const cx = (food[0] + .5) * cell, cy = (food[1] + .5) * cell;
    const pulse = 1 + Math.sin(t / 180) * .12;
    const r = cell * .32 * pulse;
    ctx.save();
    const halo = ctx.createRadialGradient(cx, cy, 0, cx, cy, cell * 1.3);
    halo.addColorStop(0, 'rgba(232,121,249,.35)'); halo.addColorStop(1, 'rgba(232,121,249,0)');
    ctx.fillStyle = halo; ctx.fillRect(cx - cell * 1.3, cy - cell * 1.3, cell * 2.6, cell * 2.6);
    ctx.shadowColor = '#e879f9'; ctx.shadowBlur = 20;
    const g = ctx.createRadialGradient(cx - r * .35, cy - r * .35, r * .1, cx, cy, r);
    g.addColorStop(0, '#fdf4ff'); g.addColorStop(.45, '#f0abfc'); g.addColorStop(1, '#c026d3');
    ctx.fillStyle = g;
    // hexagon, slowly spinning
    const rot = t / 1400;
    const hex = (rad) => {
      ctx.beginPath();
      for (let i = 0; i < 6; i++) {
        const a = rot + i * Math.PI / 3;
        const x = cx + Math.cos(a) * rad, y = cy + Math.sin(a) * rad;
        i ? ctx.lineTo(x, y) : ctx.moveTo(x, y);
      }
      ctx.closePath();
    };
    ctx.lineJoin = 'round';
    hex(r * 1.12); ctx.fill();
    ctx.shadowBlur = 0;
    ctx.strokeStyle = 'rgba(253,244,255,.75)'; ctx.lineWidth = Math.max(1, cell * .05);
    hex(r * .62); ctx.stroke();
    ctx.restore();
  }

  function hexPath(cx, cy, rad, rot) {
    ctx.beginPath();
    for (let i = 0; i < 6; i++) {
      const a = rot + i * Math.PI / 3;
      const x = cx + Math.cos(a) * rad, y = cy + Math.sin(a) * rad;
      i ? ctx.lineTo(x, y) : ctx.moveTo(x, y);
    }
    ctx.closePath();
  }

  // Power food: a bigger cyan hexagon with a spinning ring; blinks before it disappears.
  function drawSpecial(t, now) {
    if (!special) return;
    const left = special[2] - (now - msgAt);
    if (left < 2000 && Math.sin(t / 55) < -.2) return;
    const cx = (special[0] + .5) * cell, cy = (special[1] + .5) * cell;
    const r = cell * .4 * (1 + Math.sin(t / 140) * .1);
    ctx.save();
    const halo = ctx.createRadialGradient(cx, cy, 0, cx, cy, cell * 1.8);
    halo.addColorStop(0, 'rgba(34,211,238,.4)'); halo.addColorStop(1, 'rgba(34,211,238,0)');
    ctx.fillStyle = halo; ctx.fillRect(cx - cell * 1.8, cy - cell * 1.8, cell * 3.6, cell * 3.6);
    ctx.shadowColor = '#22d3ee'; ctx.shadowBlur = 24;
    const g = ctx.createRadialGradient(cx - r * .35, cy - r * .35, r * .1, cx, cy, r * 1.1);
    g.addColorStop(0, '#ecfeff'); g.addColorStop(.5, '#67e8f9'); g.addColorStop(1, '#0891b2');
    ctx.fillStyle = g; ctx.lineJoin = 'round';
    hexPath(cx, cy, r * 1.1, -t / 900); ctx.fill();
    ctx.shadowBlur = 0;
    ctx.strokeStyle = 'rgba(165,243,252,.85)'; ctx.lineWidth = Math.max(1, cell * .06);
    ctx.setLineDash([cell * .18, cell * .14]); ctx.lineDashOffset = -t / 40;
    hexPath(cx, cy, r * 1.65, t / 700); ctx.stroke();
    ctx.restore();
  }

  // Obstacles: dashed blinking outline while warning, solid neon-rose blocks when deadly.
  function drawObstacles(t, now) {
    const since = now - msgAt;
    for (const o of obstacles) {
      const x = o[0] * cell, y = o[1] * cell, left = o[3] - since, pad = cell * .08;
      ctx.save();
      if (o[2] === 0) {
        ctx.globalAlpha = .35 + .35 * Math.sin(t / 70);
        ctx.strokeStyle = '#fb7185'; ctx.lineWidth = Math.max(1, cell * .07);
        ctx.setLineDash([cell * .2, cell * .14]);
        ctx.strokeRect(x + pad, y + pad, cell - pad * 2, cell - pad * 2);
        ctx.fillStyle = 'rgba(251,113,133,.12)';
        ctx.fillRect(x + pad, y + pad, cell - pad * 2, cell - pad * 2);
      } else {
        ctx.globalAlpha = Math.max(0, Math.min(1, left / 700));
        ctx.shadowColor = 'rgba(244,63,94,.85)'; ctx.shadowBlur = cell * .6;
        const g = ctx.createLinearGradient(x, y, x + cell, y + cell);
        g.addColorStop(0, '#4c0519'); g.addColorStop(1, '#1f0410');
        ctx.fillStyle = g;
        ctx.beginPath(); ctx.roundRect(x + pad, y + pad, cell - pad * 2, cell - pad * 2, cell * .18); ctx.fill();
        ctx.shadowBlur = 0;
        ctx.strokeStyle = '#fb7185'; ctx.lineWidth = Math.max(1, cell * .07); ctx.stroke();
        ctx.strokeStyle = 'rgba(253,164,175,.55)'; ctx.lineWidth = Math.max(1, cell * .05); ctx.lineCap = 'round';
        const k = cell * .3;
        ctx.beginPath();
        ctx.moveTo(x + k, y + k); ctx.lineTo(x + cell - k, y + cell - k);
        ctx.moveTo(x + cell - k, y + k); ctx.lineTo(x + k, y + cell - k);
        ctx.stroke();
      }
      ctx.restore();
    }
  }

  function drawSnake(dt) {
    if (!cur) return;
    const pts = points(dt), n = pts.length, dead = st === 'over';
    // Width: eases between 1 (normal) and 3 cells (wide power-up). When wide the
    // body is a full 3 cells thick head to tail: exactly what the game counts as touching.
    const wideLeft = wideMs - (performance.now() - msgAt);
    const target = st === 'play' && wideLeft > 0 ? WIDE_WF : 1;
    wf += (target - wf) * (1 - Math.exp(-dt / 110));
    const wideGlow = wf > 1.2;
    const taper = Math.max(0, 1 - (wf - 1) / (WIDE_WF - 1));
    ctx.save();
    ctx.lineCap = 'round'; ctx.lineJoin = 'round';
    ctx.shadowColor = dead ? 'rgba(244,63,94,.7)' : wideGlow ? 'rgba(34,211,238,.75)' : 'rgba(168,85,247,.85)';
    ctx.shadowBlur = cell * .7 * Math.min(wf, 2);
    for (let i = n - 1; i >= 0; i--) {
      const a = pts[i], b = pts[i + 1] || pts[i];
      ctx.strokeStyle = segColor(i, n);
      ctx.lineWidth = cell * (.78 - .18 * taper * (i / Math.max(1, n - 1))) * wf;
      ctx.beginPath(); ctx.moveTo(b[0], b[1]); ctx.lineTo(a[0], a[1]); ctx.stroke();
    }
    // head
    const [hx, hy] = pts[0];
    const hr = cell * (.46 + (wf - 1) * (1.5 - .46) / (WIDE_WF - 1)), hs = hr / (cell * .46);
    const g = ctx.createRadialGradient(hx - hr * .3, hy - hr * .3, 1, hx, hy, hr * 1.08);
    g.addColorStop(0, '#faf5ff'); g.addColorStop(1, dead ? '#fb7185' : '#c084fc');
    ctx.fillStyle = g; ctx.shadowBlur = cell * Math.min(wf, 2);
    ctx.beginPath(); ctx.arc(hx, hy, hr, 0, Math.PI * 2); ctx.fill();
    if (wideGlow && !dead) {
      ctx.shadowBlur = 0;
      ctx.strokeStyle = 'rgba(103,232,249,' + Math.min(1, (wf - 1) / 2) * .8 + ')';
      ctx.lineWidth = Math.max(1.5, cell * .08);
      ctx.beginPath(); ctx.arc(hx, hy, hr * .92, 0, Math.PI * 2); ctx.stroke();
    }
    ctx.restore();

    // eyes
    const D = DV[st === 'play' ? nd : dir] || [1, 0];
    const px = -D[1], py = D[0];
    for (const s of [-1, 1]) {
      const ex = hx + D[0] * cell * .12 * hs + px * s * cell * .19 * hs;
      const ey = hy + D[1] * cell * .12 * hs + py * s * cell * .19 * hs;
      ctx.fillStyle = '#1e0b36';
      ctx.beginPath(); ctx.arc(ex, ey, cell * .11 * hs, 0, Math.PI * 2); ctx.fill();
      if (dead) {
        ctx.strokeStyle = '#fff'; ctx.lineWidth = 1.5; const k = cell * .07 * hs;
        ctx.beginPath(); ctx.moveTo(ex - k, ey - k); ctx.lineTo(ex + k, ey + k); ctx.moveTo(ex + k, ey - k); ctx.lineTo(ex - k, ey + k); ctx.stroke();
      } else {
        ctx.fillStyle = '#fff';
        ctx.beginPath(); ctx.arc(ex + (D[0] - 1) * cell * .03 * hs, ey + (D[1] - 1) * cell * .03 * hs, cell * .04 * hs, 0, Math.PI * 2); ctx.fill();
      }
    }
    // name tag, floating above the head
    if (playerName) {
      const fs = Math.max(10, Math.round(cell * .5));
      ctx.save();
      ctx.font = '700 ' + fs + 'px system-ui,sans-serif';
      ctx.textAlign = 'center'; ctx.textBaseline = 'bottom';
      const ty = Math.max(fs + 2, hy - hr - cell * .2);
      const tx = Math.min(cell * N - 4, Math.max(4, hx));
      ctx.lineWidth = 3; ctx.strokeStyle = 'rgba(10,5,20,.85)'; ctx.lineJoin = 'round';
      ctx.strokeText(playerName, tx, ty);
      ctx.fillStyle = dead ? '#fecdd3' : wideGlow ? '#cffafe' : '#f3e8ff';
      ctx.fillText(playerName, tx, ty);
      ctx.restore();
    }
  }

  function drawEffects() {
    ctx.save();
    ctx.globalCompositeOperation = 'lighter';
    particles = particles.filter(p => (p.life -= .028) > 0);
    for (const p of particles) {
      p.x += p.vx; p.y += p.vy; p.vx *= .94; p.vy *= .94;
      ctx.fillStyle = 'hsla(' + p.hue + ',95%,72%,' + p.life + ')';
      ctx.beginPath(); ctx.arc(p.x, p.y, p.r * p.life + .3, 0, Math.PI * 2); ctx.fill();
    }
    ctx.restore();
    floaters = floaters.filter(f => (f.life -= .02) > 0);
    for (const f of floaters) {
      ctx.fillStyle = 'rgba(' + (f.color || '245,208,254') + ',' + f.life + ')';
      ctx.font = '800 ' + Math.round(cell * .7) + 'px system-ui,sans-serif';
      ctx.textAlign = 'center';
      ctx.fillText(f.text, (f.x + .5) * cell, (f.y + .2) * cell - (1 - f.life) * cell * 1.5);
    }
  }

  function frame(t) {
    const w = cell * N, h = cell * M;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    if (shake > 0) {
      ctx.translate((Math.random() - .5) * shake, (Math.random() - .5) * shake);
      shake *= .88; if (shake < .3) shake = 0;
    }
    const now = performance.now();
    drawGrid(w, h);
    drawObstacles(t, now);
    drawFood(t);
    drawSpecial(t, now);
    const dt = lastFrameT ? Math.min(100, t - lastFrameT) : 16;
    lastFrameT = t;
    drawSnake(dt);
    drawEffects();
    // power-up timer bar
    if (wideMs > 0 && st === 'play') {
      const left = Math.max(0, wideMs - (now - msgAt));
      powerFill.style.width = (left / wideMax * 100).toFixed(1) + '%';
    }
    requestAnimationFrame(frame);
  }

  const footerEl = document.querySelector('footer');
  if (TOUCH && footerEl) footerEl.dataset.i18n = 'footerTouch';
  showOverlay('connecting');
  applyLang();
  if (WEB) startWasm(); else connect();
  requestAnimationFrame(frame);
})();
</script>
</body>
</html>
"##;

// ───────────────────────────── Tests (rustc --test main.rs) ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_accept_matches_rfc6455() {
        assert_eq!(ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn base64_padding() {
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
    }

    #[test]
    fn hitting_wall_ends_game() {
        let mut g = Game::new(42);
        g.handle_command("S");
        assert_eq!(g.state, State::Playing);
        for _ in 0..W {
            g.step();
        }
        assert_eq!(g.state, State::Over);
        g.handle_command("S");
        assert_eq!(g.state, State::Playing);
        assert_eq!(g.score, 0);
        assert_eq!(g.snake.len(), 3);
    }

    #[test]
    fn eating_grows_and_scores() {
        let mut g = Game::new(7);
        g.start();
        let (hx, hy) = g.snake[0];
        g.food = (hx + 1, hy);
        g.step();
        assert_eq!(g.score, 10);
        assert_eq!(g.snake.len(), 4);
        assert!(!g.snake.contains(&g.food));
    }

    #[test]
    fn reverse_turn_is_ignored() {
        let mut g = Game::new(1);
        g.start();
        g.turn(Dir::Left); // opposite of Right
        assert!(g.queue.is_empty());
        g.turn(Dir::Up);
        g.turn(Dir::Left); // valid after Up
        assert_eq!(g.queue.len(), 2);
    }

    /// A playing game with a known layout: head at (9,12) moving right, food out of the way.
    fn fixture() -> Game {
        let mut g = Game::new(3);
        g.start();
        g.food = (0, 0);
        g.special = None;
        g.next_special_at = u64::MAX;
        g
    }

    fn put_obstacle(g: &mut Game, cells: Vec<(i32, i32)>, armed: bool) {
        let arm_at = if armed { 0 } else { g.clock + 10_000 };
        g.obstacles.push(Obstacle { cells, arm_at, expire_at: g.clock + 60_000 });
    }

    #[test]
    fn armed_obstacle_kills() {
        let mut g = fixture();
        put_obstacle(&mut g, vec![(10, 12)], true);
        g.step();
        assert_eq!(g.state, State::Over);
    }

    #[test]
    fn warning_obstacle_is_harmless() {
        let mut g = fixture();
        put_obstacle(&mut g, vec![(10, 12)], false);
        g.step();
        assert_eq!(g.state, State::Playing);
    }

    #[test]
    fn special_food_makes_wide_and_wide_smashes() {
        let mut g = fixture();
        g.special = Some(Special { pos: (10, 12), expire_at: g.clock + 60_000 });
        g.step();
        assert!(g.is_wide());
        assert_eq!(g.score, SPECIAL_POINTS);
        // An armed obstacle in a side lane (one row below the head's path) gets smashed.
        put_obstacle(&mut g, vec![(12, 13)], true);
        g.step();
        assert_eq!(g.state, State::Playing);
        assert!(g.obstacles.is_empty());
        assert_eq!(g.smashed, vec![(12, 13)]);
        assert_eq!(g.score, SPECIAL_POINTS + SMASH_POINTS);
    }

    #[test]
    fn wide_wears_off() {
        let mut g = fixture();
        g.wide_until = g.clock + 1;
        g.step();
        assert!(!g.is_wide());
        put_obstacle(&mut g, vec![(11, 12)], true);
        g.step();
        assert_eq!(g.state, State::Over);
    }

    #[test]
    fn obstacles_start_at_200_and_avoid_the_head() {
        let mut g = fixture();
        g.score = OBSTACLE_SCORE - 10;
        for _ in 0..5 {
            g.step();
        }
        assert_eq!(g.state, State::Playing);
        assert!(g.obstacles.is_empty());
        let mut g = fixture();
        g.score = OBSTACLE_SCORE;
        g.step();
        assert_eq!(g.obstacles.len(), 1);
        let (hx, hy) = g.snake[0];
        for &(x, y) in &g.obstacles[0].cells {
            assert!((x - hx).abs() + (y - hy).abs() > 4);
            assert!(!g.snake.contains(&(x, y)) && (x, y) != g.food);
        }
    }

    #[test]
    fn speed_never_changes() {
        let mut g = fixture();
        assert_eq!(g.interval_ms(), TICK_MS);
        g.score = 5000;
        assert_eq!(g.interval_ms(), TICK_MS);
        let (hx, hy) = g.snake[0];
        g.food = (hx + 1, hy);
        g.step();
        assert_eq!(g.score, 5010);
        assert_eq!(g.interval_ms(), TICK_MS);
    }

    #[test]
    fn obstacles_are_single_cells() {
        let mut g = fixture();
        g.score = OBSTACLE_SCORE;
        for _ in 0..200 {
            g.spawn_obstacle();
        }
        assert!(!g.obstacles.is_empty());
        assert!(g.obstacles.iter().all(|o| o.cells.len() == 1));
    }

    #[test]
    fn wide_body_eats_and_smashes_along_its_length() {
        // Snake: head (9,12), body (8,12), (7,12), moving right.
        let mut g = fixture();
        g.wide_until = g.clock + 60_000;
        // Food beside the tail end of the body (not near the head) is eaten.
        g.food = (7, 13);
        g.step();
        assert_eq!(g.score, 10);
        assert_eq!(g.snake.len(), 4);
        // An armed obstacle beside the body is smashed, not ignored.
        g.food = (0, 0);
        put_obstacle(&mut g, vec![(8, 11)], true);
        g.step();
        assert_eq!(g.state, State::Playing);
        assert!(g.obstacles.is_empty());
        assert_eq!(g.smashed, vec![(8, 11)]);
        assert_eq!(g.score, 10 + SMASH_POINTS);
    }

    #[test]
    fn nothing_spawns_under_the_wide_body() {
        let mut g = fixture();
        g.wide_until = u64::MAX;
        for _ in 0..300 {
            assert!(g.spawn_food());
            assert!(g.snake.iter().all(|&s| !near(s, g.food)));
        }
    }

    #[test]
    fn json_has_new_fields() {
        let mut g = fixture();
        put_obstacle(&mut g, vec![(3, 3)], true);
        let j = g.to_json();
        assert!(j.contains("\"o\":[[3,3,1,"));
        assert!(j.contains("\"sp\":null"));
        assert!(j.contains("\"wd\":0"));
    }

    #[test]
    fn frame_roundtrip_masked() {
        let payload = b"U";
        let mask = [1u8, 2, 3, 4];
        let mut f = vec![0x81, 0x80 | 1];
        f.extend_from_slice(&mask);
        f.push(payload[0] ^ mask[0]);
        let (op, p, used) = parse_frame(&f).unwrap();
        assert_eq!((op, p.as_slice(), used), (1, &b"U"[..], f.len()));
    }
}
