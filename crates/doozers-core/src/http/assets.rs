//! Static assets compiled into the binary: the vendored `htmx` and its SSE extension, the
//! stylesheet, the favicon, and the scripts of the new-agent form, the MCP server form, the SSH keys
//! page, the passkey pages, and the times of every page.
//!
//! Every asset's path changes whenever its content does (a version for the vendored files, a
//! content hash for our own), so all of them are served as `immutable` for a year. Pages link them
//! through these constants and functions (askama: `{{ crate::http::assets::HTMX.path }}`), never by
//! a hand-written path.

use std::sync::LazyLock;

use axum::Router;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use sha2::{Digest, Sha256};

/// `Content-Type` of JavaScript (RFC 9239).
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
/// `Content-Type` of CSS.
const CSS: &str = "text/css; charset=utf-8";
/// `Content-Type` of SVG.
const SVG: &str = "image/svg+xml";
/// `Content-Type` of an ICO file.
const ICO: &str = "image/vnd.microsoft.icon";
/// `Cache-Control` of every asset: its path changes with its content, so a cached copy never
/// goes stale.
pub(crate) const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// `Cache-Control` of [`FAVICON_ICO`]: a day, so a new icon shows up soon after an upgrade.
pub(crate) const FAVICON_ICO_CACHE: &str = "public, max-age=86400";

/// One file served from memory.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    /// The URL path, starting with `/static/`.
    pub path: &'static str,
    /// The `Content-Type` it is served with.
    pub content_type: &'static str,
    /// The file.
    pub body: &'static [u8],
}

/// `htmx` 2.0.11 (`htmx.org` on npm, `dist/htmx.min.js`, 0BSD).
pub const HTMX: Asset = Asset {
    path: "/static/htmx-2.0.11.min.js",
    content_type: JAVASCRIPT,
    body: include_bytes!("../../assets/vendor/htmx-2.0.11/htmx.min.js"),
};

/// The `htmx` SSE extension 2.2.4 (`htmx-ext-sse` on npm, `dist/sse.min.js`, 0BSD). Load it after
/// [`HTMX`]; it registers itself with `htmx`.
pub const HTMX_SSE: Asset = Asset {
    path: "/static/htmx-ext-sse-2.2.4.min.js",
    content_type: JAVASCRIPT,
    body: include_bytes!("../../assets/vendor/htmx-ext-sse-2.2.4/sse.min.js"),
};

const STYLESHEET_BODY: &[u8] = include_bytes!("../../assets/doozers.css");

static STYLESHEET_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("doozers", STYLESHEET_BODY, "css"));

/// The URL path of the stylesheet: `/static/doozers-<hash>.css`.
pub fn stylesheet_path() -> &'static str {
    STYLESHEET_PATH.as_str()
}

/// The stylesheet, at [`stylesheet_path`].
pub fn stylesheet() -> Asset {
    Asset {
        path: stylesheet_path(),
        content_type: CSS,
        body: STYLESHEET_BODY,
    }
}

const FAVICON_SVG_BODY: &[u8] = include_bytes!("../../assets/favicon.svg");

static FAVICON_SVG_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("favicon", FAVICON_SVG_BODY, "svg"));

/// The URL path of the SVG favicon: `/static/favicon-<hash>.svg`.
pub fn favicon_svg_path() -> &'static str {
    FAVICON_SVG_PATH.as_str()
}

/// The SVG favicon, at [`favicon_svg_path`]: the "D" of the brand mark in the page header.
pub fn favicon_svg() -> Asset {
    Asset {
        path: favicon_svg_path(),
        content_type: SVG,
        body: FAVICON_SVG_BODY,
    }
}

/// The URL path of the `.ico` favicon, where browsers look for it when a page links nothing.
pub const FAVICON_ICO_PATH: &str = "/favicon.ico";

/// The `.ico` favicon for browsers without SVG icons: the same "D" at 32 and 16 pixels, as PNGs in
/// an ICO file. It lives at a fixed path, so unlike the other assets it isn't `immutable`.
pub const FAVICON_ICO: Asset = Asset {
    path: FAVICON_ICO_PATH,
    content_type: ICO,
    body: include_bytes!("../../assets/favicon.ico"),
};

const AGENT_FORM_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/agent-form.js");

static AGENT_FORM_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("agent-form", AGENT_FORM_SCRIPT_BODY, "js"));

/// The URL path of the new-agent form's script: `/static/agent-form-<hash>.js`.
pub fn agent_form_script_path() -> &'static str {
    AGENT_FORM_SCRIPT_PATH.as_str()
}

/// The new-agent form's script, at [`agent_form_script_path`]: it fills the form's id from its name
/// as the owner types.
pub fn agent_form_script() -> Asset {
    Asset {
        path: agent_form_script_path(),
        content_type: JAVASCRIPT,
        body: AGENT_FORM_SCRIPT_BODY,
    }
}

const CHOICE_FIELDS_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/choice-fields.js");

static CHOICE_FIELDS_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("choice-fields", CHOICE_FIELDS_SCRIPT_BODY, "js"));

/// The URL path of the choice fields script: `/static/choice-fields-<hash>.js`.
pub fn choice_fields_script_path() -> &'static str {
    CHOICE_FIELDS_SCRIPT_PATH.as_str()
}

/// The choice fields script, at [`choice_fields_script_path`]: on the job and MCP server forms it
/// hides, and stops submitting, the fields the chosen option doesn't use.
pub fn choice_fields_script() -> Asset {
    Asset {
        path: choice_fields_script_path(),
        content_type: JAVASCRIPT,
        body: CHOICE_FIELDS_SCRIPT_BODY,
    }
}

const MCP_SERVER_FORM_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/mcp-server-form.js");

static MCP_SERVER_FORM_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("mcp-server-form", MCP_SERVER_FORM_SCRIPT_BODY, "js"));

/// The URL path of the MCP server form's script: `/static/mcp-server-form-<hash>.js`.
pub fn mcp_server_form_script_path() -> &'static str {
    MCP_SERVER_FORM_SCRIPT_PATH.as_str()
}

/// The MCP server form's script, at [`mcp_server_form_script_path`]: it shows "Allow insecure
/// connections" only while the URL starts with `http:`.
pub fn mcp_server_form_script() -> Asset {
    Asset {
        path: mcp_server_form_script_path(),
        content_type: JAVASCRIPT,
        body: MCP_SERVER_FORM_SCRIPT_BODY,
    }
}

const OIDC_PROVIDER_FORM_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/oidc-provider-form.js");

static OIDC_PROVIDER_FORM_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("oidc-provider-form", OIDC_PROVIDER_FORM_SCRIPT_BODY, "js"));

/// The URL path of the new identity provider form's script:
/// `/static/oidc-provider-form-<hash>.js`.
pub fn oidc_provider_form_script_path() -> &'static str {
    OIDC_PROVIDER_FORM_SCRIPT_PATH.as_str()
}

/// The new identity provider form's script, at [`oidc_provider_form_script_path`]: it fills the
/// redirect URI from the id as the admin types.
pub fn oidc_provider_form_script() -> Asset {
    Asset {
        path: oidc_provider_form_script_path(),
        content_type: JAVASCRIPT,
        body: OIDC_PROVIDER_FORM_SCRIPT_BODY,
    }
}

const COPY_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/copy-button.js");

static COPY_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("copy-button", COPY_SCRIPT_BODY, "js"));

/// The URL path of the copy button's script: `/static/copy-button-<hash>.js`.
pub fn copy_script_path() -> &'static str {
    COPY_SCRIPT_PATH.as_str()
}

/// The copy button's script, at [`copy_script_path`]: it makes a page's Copy buttons copy the
/// field they name, such as a public key or the `/link` message.
pub fn copy_script() -> Asset {
    Asset {
        path: copy_script_path(),
        content_type: JAVASCRIPT,
        body: COPY_SCRIPT_BODY,
    }
}

const TIMEZONE_PICKER_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/timezone-picker.js");

static TIMEZONE_PICKER_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("timezone-picker", TIMEZONE_PICKER_SCRIPT_BODY, "js"));

/// The URL path of the time zone fields' script: `/static/timezone-picker-<hash>.js`.
pub fn timezone_picker_script_path() -> &'static str {
    TIMEZONE_PICKER_SCRIPT_PATH.as_str()
}

/// The time zone fields' script, at [`timezone_picker_script_path`]: it shows a button that fills
/// the field with the browser's time zone.
pub fn timezone_picker_script() -> Asset {
    Asset {
        path: timezone_picker_script_path(),
        content_type: JAVASCRIPT,
        body: TIMEZONE_PICKER_SCRIPT_BODY,
    }
}

const RELATIVE_TIME_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/relative-time.js");

static RELATIVE_TIME_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("relative-time", RELATIVE_TIME_SCRIPT_BODY, "js"));

/// The URL path of the times' script: `/static/relative-time-<hash>.js`.
pub fn relative_time_script_path() -> &'static str {
    RELATIVE_TIME_SCRIPT_PATH.as_str()
}

/// The times' script, at [`relative_time_script_path`]: it keeps the text of every `<time>` element
/// relative ("5 minutes ago") within 24 hours of now and absolute beyond, as the page stays open.
pub fn relative_time_script() -> Asset {
    Asset {
        path: relative_time_script_path(),
        content_type: JAVASCRIPT,
        body: RELATIVE_TIME_SCRIPT_BODY,
    }
}

const LANGUAGE_PICKER_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/language-picker.js");

static LANGUAGE_PICKER_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("language-picker", LANGUAGE_PICKER_SCRIPT_BODY, "js"));

/// The URL path of the language and locale fields' script: `/static/language-picker-<hash>.js`.
pub fn language_picker_script_path() -> &'static str {
    LANGUAGE_PICKER_SCRIPT_PATH.as_str()
}

/// The language and locale fields' script, at [`language_picker_script_path`]: it shows buttons
/// that fill the field with the browser's language.
pub fn language_picker_script() -> Asset {
    Asset {
        path: language_picker_script_path(),
        content_type: JAVASCRIPT,
        body: LANGUAGE_PICKER_SCRIPT_BODY,
    }
}

const COMPOSE_KEYS_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/compose-keys.js");

static COMPOSE_KEYS_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("compose-keys", COMPOSE_KEYS_SCRIPT_BODY, "js"));

/// The URL path of the message box's script: `/static/compose-keys-<hash>.js`.
pub fn compose_keys_script_path() -> &'static str {
    COMPOSE_KEYS_SCRIPT_PATH.as_str()
}

/// The message box's script, at [`compose_keys_script_path`]: it makes Enter send the message and
/// Shift+Enter add a new line, except on a touch screen.
pub fn compose_keys_script() -> Asset {
    Asset {
        path: compose_keys_script_path(),
        content_type: JAVASCRIPT,
        body: COMPOSE_KEYS_SCRIPT_BODY,
    }
}

const CHAT_SCROLL_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/chat-scroll.js");

static CHAT_SCROLL_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("chat-scroll", CHAT_SCROLL_SCRIPT_BODY, "js"));

/// The URL path of the chat page's scrolling script: `/static/chat-scroll-<hash>.js`.
pub fn chat_scroll_script_path() -> &'static str {
    CHAT_SCROLL_SCRIPT_PATH.as_str()
}

/// The chat page's scrolling script, at [`chat_scroll_script_path`]: it opens a chat at its newest
/// message and keeps the view at the bottom while the reader is there.
pub fn chat_scroll_script() -> Asset {
    Asset {
        path: chat_scroll_script_path(),
        content_type: JAVASCRIPT,
        body: CHAT_SCROLL_SCRIPT_BODY,
    }
}

const PASSKEY_SCRIPT_BODY: &[u8] = include_bytes!("../../assets/passkey.js");

static PASSKEY_SCRIPT_PATH: LazyLock<String> =
    LazyLock::new(|| hashed_path("passkey", PASSKEY_SCRIPT_BODY, "js"));

/// The URL path of the passkey script: `/static/passkey-<hash>.js`.
pub fn passkey_script_path() -> &'static str {
    PASSKEY_SCRIPT_PATH.as_str()
}

/// The passkey script, at [`passkey_script_path`]: it calls the browser's WebAuthn API on the pages
/// that add a passkey. Unlike the other scripts it isn't a convenience: WebAuthn works only from
/// script.
pub fn passkey_script() -> Asset {
    Asset {
        path: passkey_script_path(),
        content_type: JAVASCRIPT,
        body: PASSKEY_SCRIPT_BODY,
    }
}

/// Every asset served at a content-addressed path (so, not [`FAVICON_ICO`]).
pub fn all() -> [Asset; 15] {
    [
        HTMX,
        HTMX_SSE,
        stylesheet(),
        favicon_svg(),
        agent_form_script(),
        choice_fields_script(),
        mcp_server_form_script(),
        oidc_provider_form_script(),
        copy_script(),
        timezone_picker_script(),
        relative_time_script(),
        language_picker_script(),
        compose_keys_script(),
        chat_scroll_script(),
        passkey_script(),
    ]
}

/// `/static/<stem>-<hash>.<extension>`, the hash being the first 16 hex digits of the SHA-256 of
/// `body`: enough to make an accidental collision between two versions of one file implausible.
fn hashed_path(stem: &str, body: &[u8], extension: &str) -> String {
    let digest = Sha256::digest(body);
    let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("/static/{stem}-{hash}.{extension}")
}

/// A `GET` (and `HEAD`) route for every asset, and for `/favicon.ico`.
pub(super) fn routes() -> Router {
    all()
        .into_iter()
        .fold(Router::new(), |router, asset| {
            router.route(
                asset.path,
                get(move || async move { response(asset, IMMUTABLE) }),
            )
        })
        .route(
            FAVICON_ICO.path,
            get(|| async { response(FAVICON_ICO, FAVICON_ICO_CACHE) }),
        )
}

fn response(asset: Asset, cache_control: &'static str) -> Response {
    (
        [
            (CONTENT_TYPE, asset.content_type),
            (CACHE_CONTROL, cache_control),
        ],
        asset.body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_path_changes_with_the_content_only() {
        let a = hashed_path("doozers", b"body { color: red }", "css");
        assert_eq!(a, hashed_path("doozers", b"body { color: red }", "css"));
        assert_ne!(a, hashed_path("doozers", b"body { color: blue }", "css"));
        let hash = a
            .strip_prefix("/static/doozers-")
            .and_then(|rest| rest.strip_suffix(".css"))
            .unwrap();
        assert_eq!(hash.len(), 16);
        assert!(
            hash.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn chat_panes_scroll_inside_a_fixed_height_page() {
        // The chats page never scrolls as a whole: the list and the messages scroll in their own
        // panes, and the compose form stays at the foot of the window.
        let css = std::str::from_utf8(STYLESHEET_BODY).unwrap();
        let rule = |selector: &str| {
            css.split(&format!("\n{selector} {{"))
                .nth(1)
                .and_then(|rest| rest.split("\n}").next())
                .unwrap_or_else(|| panic!("the stylesheet styles {selector}"))
        };
        assert!(rule(".chats").contains("height: 100dvh;"));
        assert!(rule(".chats").contains("overflow: hidden;"));
        assert!(rule(".chat-list-pane").contains("overflow-y: auto;"));
        assert!(rule(".messages").contains("overflow-y: auto;"));
        // On a very short window the pane scrolls as a whole, and the messages keep some height,
        // so the compose form stays reachable.
        assert!(rule(".chat-pane").contains("overflow-y: auto;"));
        assert!(rule(".messages").contains("min-height: 6rem;"));
        assert!(rule(".compose").contains("flex: none;"));
    }

    #[test]
    fn the_chat_header_keeps_the_actions_beside_a_long_title() {
        // The title and the actions share the first line, and the agent goes under them at every
        // width: the title wraps inside its own space, and stops at three lines.
        let css = std::str::from_utf8(STYLESHEET_BODY).unwrap();
        let rule = |selector: &str| {
            css.split(&format!("\n{selector} {{"))
                .nth(1)
                .and_then(|rest| rest.split("\n}").next())
                .unwrap_or_else(|| panic!("the stylesheet styles {selector}"))
        };
        let head = rule(".chat-head");
        assert!(head.contains("flex-wrap: wrap;"));
        // The title can shrink to 4 rem, so Rename, Archive or Unarchive, and Delete fit beside it
        // down to a 320 px screen.
        assert!(head.contains("flex: 1 1 4rem;"));
        assert!(head.contains("min-width: 0;"));
        assert!(head.contains("line-clamp: 3;"));
        assert!(head.contains("flex: 0 0 100%;"));
        assert!(!head.contains("max-width"));
        assert!(rule(".chat-actions").contains("flex: none;"));
        // Rename is a word, and a pencil on the narrowest screens.
        assert!(rule(".chat-rename svg").contains("display: none;"));
        let pencil = css
            .split("@media (width < 400px) {\n  .chat-rename {")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the stylesheet shows the pencil on narrow screens");
        assert!(pencil.contains("width: 34px;"));
        assert!(pencil.contains("& .chat-rename-label {"));
        // Narrow screens put "All chats" on its own line without widening its link: it keeps the
        // size of its text, and a pseudo-element breaks the line.
        let narrow = css
            .split("@media (width < 1024px) {")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .unwrap();
        assert!(narrow.contains("&::after {"));
        assert!(narrow.contains("flex-basis: 100%;"));
        assert!(!narrow.contains("flex: 0 0 100%"));
    }

    #[test]
    fn placeholders_use_the_faint_text_color() {
        // Browsers' own gray is #757575, 4.3:1 on `--surface-inset` (#f6f8fc). `--text-faint` is
        // #5f6d88 there (4.9:1) and #8e9fc2 on dark (6.8:1), and `opacity: 1` stops Firefox from
        // fading it.
        let css = std::str::from_utf8(STYLESHEET_BODY).unwrap();
        let rule = css
            .split("::placeholder {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("the stylesheet styles ::placeholder");
        assert!(rule.contains("color: var(--text-faint);"), "{rule}");
        assert!(rule.contains("opacity: 1;"), "{rule}");
    }
}
