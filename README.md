# The Snake

A modern snake game with a purple-black theme. All the game logic is written in Rust, in a single file: `main.rs`.

**Play:** https://chindanai-o.github.io/The-Snake/

## How to play
- Arrow keys (or WASD) to move. On a phone, swipe on the board.
- `Space` / `Enter` to start or restart.
- Food: +10 points, and the snake grows longer.
- **Power food** (cyan hexagon): +30 points, and the snake grows 3 cells wide for 10 seconds.
- **Obstacles** appear and disappear once you reach 200 points. Hitting one ends the game, unless you are wide: then it breaks (+20).
- English / 日本語 language switch.

## Build
Uses only the standard library: no crates and no Cargo.

```sh
# Play locally (a small built-in web server that opens the browser)
rustc -O main.rs
./main

# Build the static page (index.html, with the game embedded as WebAssembly)
rustup target add wasm32-unknown-unknown
rustc -O --target wasm32-unknown-unknown --crate-type cdylib -C strip=symbols main.rs -o snake.wasm
rustc -O main.rs
./main --build-web snake.wasm index.html
```
