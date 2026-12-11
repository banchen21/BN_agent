//! Web fetch and search tools.

use crate::{clip_chars, Shared};
use plugin_interface::*;
use regex::{Captures, Regex};
use serde_json::Value;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

const USER_AGENT: &str = "BN-Agent/0.1 (+local tool runtime)";

static RE_SCRIPT: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?is)<script\b[^>]*>.*?</script>").unwrap());
static RE_STYLE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?is)<style\b[^>]*>.*?</style>").unwrap());
static RE_BLOCK: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(
        r"(?is)</?(?:p|div|br|li|tr|h[1-6]|section|article|header|footer|pre|blockquote)\b[^>]*>",
    )
    .unwrap()
});
static RE_TAG: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?is)<[^>]+>").unwrap());
static RE_NUM_ENTITY: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)&#(x?)([0-9a-f]+);").unwrap());
static RE_RESULT_ANCHOR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?is)<a([^>]*class="[^"]*result__a[^"]*"[^>]*)>(.*?)</a>"#).unwrap()
});
static RE_HREF: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r#"(?is)href="([^"]+)""#).unwrap());
static RE_SNIPPET: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?is)<[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</[^>]+>"#).unwrap()
});
static RE_BING_RESULT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?is)<li[^>]*class="[^"]*b_algo[^"]*"[^>]*>(.*?)</li>"#).unwrap()
});
static RE_BING_TITLE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?is)<h2[^>]*>.*?<a[^>]+href="([^"]+)"[^>]*>(.*?)</a>.*?</h2>"#).unwrap()
});
static RE_BING_SNIPPET: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?is)<p[^>]*class="[^"]*b_lineclamp[^"]*"[^>]*>(.*?)</p>"#).unwrap()
});
static RE_BING_SNIPPET_FALLBACK: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?is)<div[^>]*class="[^"]*b_caption[^"]*"[^>]*>.*?<p[^>]*>(.*?)</p>"#).unwrap()
});

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn arg_usize(args: &Value, key: &str, default: usize, min: usize, max: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
        .clamp(min, max)
}

fn html_to_text(html: &str) -> String {
    let without_scripts = RE_SCRIPT.replace_all(html, " ");
    let without_styles = RE_STYLE.replace_all(&without_scripts, " ");
    let blocks = RE_BLOCK.replace_all(&without_styles, "\n");
    let text = RE_TAG.replace_all(&blocks, " ");
    let decoded = decode_entities(&text);
    decoded
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn html_to_inline_text(html: &str) -> String {
    html_to_text(html)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_entities(input: &str) -> String {
    let numeric = RE_NUM_ENTITY.replace_all(input, |captures: &Captures| {
        let radix = if captures
            .get(1)
            .map(|m| !m.as_str().is_empty())
            .unwrap_or(false)
        {
            16
        } else {
            10
        };
        captures
            .get(2)
            .and_then(|value| u32::from_str_radix(value.as_str(), radix).ok())
            .and_then(char::from_u32)
            .map(|ch| ch.to_string())
            .unwrap_or_default()
    });
    numeric
        .replace("&nbsp;", " ")
        .replace("&ensp;", " ")
        .replace("&emsp;", " ")
        .replace("&thinsp;", " ")
        .replace("&middot;", "·")
        .replace("&hellip;", "…")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&lsquo;", "‘")
        .replace("&rsquo;", "’")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”")
        .replace("&copy;", "©")
        .replace("&reg;", "®")
        .replace("&trade;", "™")
        .replace("&bull;", "•")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || ip.is_unspecified()
                || ip.octets()[0] == 0
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            if segments[..6] == [0, 0, 0, 0, 0, 0xffff] {
                let last = ((segments[6] as u32) << 16) | segments[7] as u32;
                return is_private_ip(IpAddr::V4(last.into()));
            }
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn host_is_private(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host == "metadata.google.internal"
    {
        return true;
    }
    host.parse::<IpAddr>().map(is_private_ip).unwrap_or(false)
}

fn check_url(url: &Url, allow_private: bool) -> Result<(), String> {
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(format!("unsupported URL scheme: {other}")),
    }
    let Some(host) = url.host_str() else {
        return Err("URL has no host".to_string());
    };
    if allow_private {
        return Ok(());
    }
    if host_is_private(host) {
        return Err("private/local network URLs are disabled".to_string());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(addresses) = (host, port).to_socket_addrs() {
        if addresses
            .into_iter()
            .any(|address| is_private_ip(address.ip()))
        {
            return Err("URL resolves to a private/local address".to_string());
        }
    }
    Ok(())
}

fn build_client(shared: &Shared, timeout_secs: u64) -> Result<reqwest::blocking::Client, String> {
    let allow_private = shared.config.allow_private_network;
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if let Err(reason) = check_url(attempt.url(), allow_private) {
            return attempt.error(reason);
        }
        attempt.follow()
    });
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent(USER_AGENT)
        .redirect(redirect);
    if !shared.config.web_proxy.trim().is_empty() {
        builder = builder.proxy(
            reqwest::Proxy::all(shared.config.web_proxy.trim())
                .map_err(|error| format!("invalid web_proxy: {error}"))?,
        );
    }
    builder
        .build()
        .map_err(|error| format!("create HTTP client: {error}"))
}

fn read_response_limited(
    mut response: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut body = Vec::new();
    response
        .by_ref()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("read response: {error}"))?;
    let truncated = body.len() > max_bytes;
    body.truncate(max_bytes);
    Ok((body, truncated))
}

pub struct WebFetchTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for WebFetchTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "web_fetch".into(),
            description: "Fetch an http(s) URL and return readable text. HTML is stripped to text; JSON/plain text is returned as-is. Private/localhost targets are blocked unless allow_private_network is enabled in plugin config.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "timeout_secs": {"type": "integer", "minimum": 3, "maximum": 120},
                    "max_chars": {"type": "integer", "minimum": 1000, "maximum": 500000}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let Some(raw_url) = arg_str(args, "url") else {
            return ToolResult::err("missing parameter: url");
        };
        let url = match Url::parse(raw_url) {
            Ok(url) => url,
            Err(error) => return ToolResult::err(&format!("invalid url: {error}")),
        };
        if let Err(error) = check_url(&url, self.shared.config.allow_private_network) {
            return ToolResult::err(&error);
        }
        let timeout = arg_usize(
            args,
            "timeout_secs",
            self.shared.config.web_timeout_secs as usize,
            3,
            120,
        ) as u64;
        let client = match build_client(&self.shared, timeout) {
            Ok(client) => client,
            Err(error) => return ToolResult::err(&error),
        };
        let response = match client.get(url.clone()).send() {
            Ok(response) => response,
            Err(error) => return ToolResult::err(&format!("fetch {url}: {error}")),
        };
        let status = response.status();
        let final_url = response.url().clone();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let (bytes, truncated) =
            match read_response_limited(response, self.shared.config.web_max_bytes) {
                Ok(body) => body,
                Err(error) => return ToolResult::err(&error),
            };
        let raw_text = String::from_utf8_lossy(&bytes).into_owned();
        let text = if content_type.to_ascii_lowercase().contains("html")
            || raw_text.trim_start().starts_with('<')
        {
            html_to_text(&raw_text)
        } else {
            raw_text
        };
        let max_chars = arg_usize(
            args,
            "max_chars",
            self.shared.config.web_max_chars,
            1_000,
            500_000,
        );
        let body = clip_chars(&text, max_chars);
        let mut output = format!(
            "url: {final_url}\nstatus: {status}\ncontent-type: {content_type}\nbytes: {}\n",
            bytes.len()
        );
        if truncated {
            output.push_str("truncated: true\n");
        }
        output.push_str("---\n");
        output.push_str(&body);
        ToolResult::ok(&clip_chars(&output, self.shared.config.max_output_chars))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

fn normalize_search_url(raw: &str) -> String {
    let raw = raw.trim();
    let raw = if raw.starts_with("//") {
        format!("https:{raw}")
    } else {
        raw.to_string()
    };
    let Ok(url) = Url::parse(&raw) else {
        return raw;
    };
    if url.host_str() == Some("duckduckgo.com") && url.path() == "/l/" {
        if let Some((_, target)) = url.query_pairs().find(|(key, _)| key == "uddg") {
            return target.into_owned();
        }
    }
    url.to_string()
}

fn parse_ddg_results(html: &str, limit: usize) -> Vec<SearchResult> {
    let anchors: Vec<(String, String)> = RE_RESULT_ANCHOR
        .captures_iter(html)
        .filter_map(|captures| {
            let attrs = captures.get(1)?.as_str();
            let href = RE_HREF.captures(attrs)?.get(1)?.as_str().to_string();
            let title = html_to_inline_text(captures.get(2)?.as_str());
            if href.is_empty() || title.is_empty() {
                None
            } else {
                Some((title, normalize_search_url(&href)))
            }
        })
        .collect();
    let snippets: Vec<String> = RE_SNIPPET
        .captures_iter(html)
        .filter_map(|captures| {
            captures
                .get(1)
                .map(|value| html_to_inline_text(value.as_str()))
        })
        .collect();
    anchors
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(index, (title, url))| SearchResult {
            title,
            url,
            snippet: snippets.get(index).cloned().unwrap_or_default(),
        })
        .collect()
}

fn parse_bing_results(html: &str, limit: usize) -> Vec<SearchResult> {
    RE_BING_RESULT
        .captures_iter(html)
        .take(limit)
        .filter_map(|captures| {
            let block = captures.get(1)?.as_str();
            let title_captures = RE_BING_TITLE.captures(block)?;
            let href = title_captures.get(1)?.as_str().to_string();
            let title = html_to_inline_text(title_captures.get(2)?.as_str());
            if href.is_empty() || title.is_empty() {
                return None;
            }
            let snippet = RE_BING_SNIPPET
                .captures(block)
                .or_else(|| RE_BING_SNIPPET_FALLBACK.captures(block))
                .and_then(|captures| captures.get(1))
                .map(|value| html_to_inline_text(value.as_str()))
                .unwrap_or_default();
            Some(SearchResult {
                title,
                url: decode_entities(&normalize_search_url(&href)),
                snippet,
            })
        })
        .collect()
}

fn parse_search_results(html: &str, limit: usize) -> Vec<SearchResult> {
    if html.contains("b_algo") {
        let bing = parse_bing_results(html, limit);
        if !bing.is_empty() {
            return bing;
        }
    }
    parse_ddg_results(html, limit)
}

pub struct WebSearchTool {
    pub shared: Arc<Shared>,
}

impl ToolExecutor for WebSearchTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::LazyLock<ToolDef> = std::sync::LazyLock::new(|| {
            ToolDef {
            name: "web_search".into(),
            description: "Search the web through the configured HTML search endpoint (Bing by default, DuckDuckGo HTML also supported) and return titles, URLs and snippets. Use web_fetch to read a result in detail.".into(),
            internal: false,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "count": {"type": "integer", "minimum": 1, "maximum": 10, "default": 5},
                    "timeout_secs": {"type": "integer", "minimum": 3, "maximum": 120}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
        });
        &DEF
    }

    fn execute(&self, args: &Value) -> ToolResult {
        let Some(query) = arg_str(args, "query") else {
            return ToolResult::err("missing parameter: query");
        };
        let count = arg_usize(args, "count", 5, 1, 10);
        let timeout = arg_usize(
            args,
            "timeout_secs",
            self.shared.config.web_timeout_secs as usize,
            3,
            120,
        ) as u64;
        let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let search_url = if self.shared.config.search_url.contains("{query}") {
            self.shared.config.search_url.replace("{query}", &encoded)
        } else {
            let mut base = match Url::parse(&self.shared.config.search_url) {
                Ok(url) => url,
                Err(error) => {
                    return ToolResult::err(&format!("invalid search_url: {error}"));
                }
            };
            base.query_pairs_mut().append_pair("q", query);
            base.to_string()
        };
        let url = match Url::parse(&search_url) {
            Ok(url) => url,
            Err(error) => return ToolResult::err(&format!("invalid search url: {error}")),
        };
        if let Err(error) = check_url(&url, self.shared.config.allow_private_network) {
            return ToolResult::err(&error);
        }
        let client = match build_client(&self.shared, timeout) {
            Ok(client) => client,
            Err(error) => return ToolResult::err(&error),
        };
        let response = match client.get(url).send() {
            Ok(response) => response,
            Err(error) => return ToolResult::err(&format!("search request: {error}")),
        };
        let status = response.status();
        let (bytes, truncated) =
            match read_response_limited(response, self.shared.config.web_max_bytes.min(500_000)) {
                Ok(body) => body,
                Err(error) => return ToolResult::err(&error),
            };
        let html = String::from_utf8_lossy(&bytes);
        let results = parse_search_results(&html, count);
        if results.is_empty() {
            return ToolResult::ok(&format!(
                "status: {status}\n(no search results parsed; the endpoint may have blocked or changed its HTML)"
            ));
        }
        let mut output = format!("query: {query}\nstatus: {status}\n");
        if truncated {
            output.push_str("truncated: true\n");
        }
        output.push_str("---\n");
        for (index, result) in results.iter().enumerate() {
            output.push_str(&format!(
                "{}. {}\n   {}\n",
                index + 1,
                result.title,
                result.url
            ));
            if !result.snippet.is_empty() {
                output.push_str(&format!("   {}\n", result.snippet));
            }
        }
        ToolResult::ok(&clip_chars(&output, self.shared.config.max_output_chars))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_is_reduced_to_readable_text() {
        let html = r#"
            <html><head><style>.x{color:red}</style><script>alert(1)</script></head>
            <body><h1>Hello &amp; world</h1><p>a <b>bold</b> line</p><p>second</p></body>
        "#;
        let text = html_to_text(html);
        assert!(text.contains("Hello & world"));
        assert!(text.contains("a bold line"));
        assert!(text.contains("second"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn numeric_entities_decode() {
        assert_eq!(decode_entities("&#65;&#x42;"), "AB");
    }

    #[test]
    fn duckduckgo_redirect_is_unwrapped() {
        let result = normalize_search_url(
            "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1&rut=x",
        );
        assert_eq!(result, "https://example.com/a?b=1");
    }

    #[test]
    fn search_results_are_parsed() {
        let html = r#"
          <a class="result__a" href="https://example.com/one">One &amp; Two</a>
          <a class="result__snippet">First snippet</a>
          <a href="https://example.com/two" class="result__a">Second</a>
          <a class="result__snippet">Second snippet</a>
        "#;
        let results = parse_search_results(html, 5);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "One & Two");
        assert_eq!(results[0].url, "https://example.com/one");
        assert_eq!(results[0].snippet, "First snippet");
        assert_eq!(results[1].url, "https://example.com/two");
    }

    #[test]
    fn bing_results_are_parsed() {
        let html = r#"
          <li class="b_algo"><h2><a href="https://www.rust-lang.org/">Rust
            Programming Language</a></h2>
            <div class="b_caption"><p class="b_lineclamp2">Fast and memory efficient.</p></div>
          </li>
          <li class="b_algo"><h2><a target="_blank" href="https://example.com/docs">Docs</a></h2>
            <p class="b_lineclamp2">Documentation &amp; examples</p>
          </li>
        "#;
        let results = parse_search_results(html, 5);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://www.rust-lang.org/");
        assert!(results[0].title.contains("Rust Programming Language"));
        assert_eq!(results[0].snippet, "Fast and memory efficient.");
        assert_eq!(results[1].snippet, "Documentation & examples");
    }

    #[test]
    fn private_hosts_are_blocked() {
        assert!(host_is_private("localhost"));
        assert!(host_is_private("127.0.0.1"));
        assert!(host_is_private("192.168.1.2"));
        assert!(host_is_private("::1"));
        assert!(!host_is_private("example.com"));
    }
}
