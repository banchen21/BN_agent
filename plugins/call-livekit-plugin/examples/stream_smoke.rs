//! 手工冒烟：直接跑一遍插件里的 `AgentBackend::chat_stream`，验证
//! 主后端 `/api/chat/voice/stream` 的 SSE 契约（首字延迟、增量、结束帧）。
//!
//! ```text
//! cargo run -p call-livekit-plugin --example stream_smoke
//! ```
//!
//! 需要 main-app 已经在 18080 跑着，且 `.env` 里的 API_KEY 能读到。

use call_livekit_plugin::agent::AgentBackend;
use call_livekit_plugin::config::CallConfig;
use std::time::Instant;

fn api_key() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../main-app/.env");
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    for line in text.lines() {
        if let Some(v) = line.trim().strip_prefix("API_KEY=") {
            return v.trim().to_string();
        }
    }
    String::new()
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");

    rt.block_on(async {
        let mut config = CallConfig::default();
        config.backend_url = "http://127.0.0.1:18080".to_string();
        config.backend_api_key = api_key();

        let base = config.backend_url.clone();
        let backend = AgentBackend::from_config(
            &config,
            format!("{base}/api/chat"),
            format!("{base}/api/chat/append"),
            format!("{base}/api/tools/call"),
        );
        println!("stream_url = {}", backend.stream_url);

        let started = Instant::now();
        let mut rx = backend.chat_stream("在吗，说两句", "android:yueyue", "主人");
        let mut deltas = 0;
        while let Some(event) = rx.recv().await {
            match event {
                call_livekit_plugin::agent::ChatDelta::Delta(d) => {
                    deltas += 1;
                    if deltas <= 3 || deltas % 10 == 0 {
                        println!("+{:>5.0}ms delta#{deltas}: {d:?}", ms(started));
                    }
                }
                call_livekit_plugin::agent::ChatDelta::Done(content) => {
                    println!("+{:>5.0}ms done: {content:?}", ms(started));
                    println!("共 {deltas} 个增量，总耗时 {:.2}s", started.elapsed().as_secs_f64());
                    return;
                }
                call_livekit_plugin::agent::ChatDelta::Error(e) => {
                    println!("+{:>5.0}ms error: {e}", ms(started));
                    return;
                }
            }
        }
        println!("流没有 done 就结束了");
    });
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}
