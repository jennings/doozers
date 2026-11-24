//! Times on the pages: one place that turns a stored time into what the reader sees, so no page
//! formats one itself. Design: `Docs/technical/web-channel.md#times`.
//!
//! A handler asks [`WebApp::times`] for the signed-in user's [`Times`] and shows each stored time
//! with [`Times::show`]. The result is a `<time>` element that askama writes as it is, with no
//! `|safe` in a template:
//!
//! ```html
//! <time datetime="2026-11-24T21:10:09Z" title="2026-11-24 13:10:09 -08:00"
//!       data-absolute="24 Nov 26 1:10 pm" data-now="2026-11-24T21:15:09Z">5 minutes ago</time>
//! ```
//!
//! The text is relative while the time is within 24 hours of now and absolute otherwise, in the
//! user's zone and formats. `data-absolute` carries the absolute text, so `assets/relative-time.js`
//! can switch between the two as the page ages without knowing the zone or the formats.
//! `data-now` is the server's time when the element was written, so the script can count from the
//! server's clock and not the browser's.

use std::fmt;

use askama::filters::{Escaper, Html, HtmlSafe};
use doozers_types::{Timestamp, UserId};

use super::pages::WebApp;
use crate::agent_loop::history::message_timezone;
use crate::time_format::TimeStyle;

/// The times of one request: how the signed-in user wants them written, and what time it is.
pub(super) struct Times {
    style: TimeStyle,
    now: Timestamp,
}

impl Times {
    /// Times written in `style` at `now`.
    pub(super) fn new(style: TimeStyle, now: Timestamp) -> Self {
        Self { style, now }
    }

    /// The `<time>` element of `at`.
    pub(super) fn show(&self, at: Timestamp) -> TimeView {
        TimeView {
            iso: at.to_string(),
            title: self.style.tooltip(at),
            absolute: self.style.absolute(at),
            label: self.style.label(at, self.now),
            now: self.now.to_string(),
        }
    }
}

impl WebApp {
    /// The [`Times`] for `user`: their time zone, else `core.timezone`, else the system's, and
    /// their date and time formats.
    pub(super) fn times(&self, user: &UserId) -> Times {
        let channel = &self.inner.channel;
        let config = self.inner.agents.get();
        let zone = message_timezone(channel.users(), Some(user), &config.core);
        let directory = channel.users().get();
        let (date, time) = directory
            .user(user)
            .map(|user| (user.date_format, user.time_format))
            .unwrap_or_default();
        Times::new(TimeStyle::new(zone, date, time), self.inner.clock.now())
    }
}

/// A time as the page shows it. Its [`Display`](fmt::Display) is the escaped `<time>` element, and
/// [`HtmlSafe`] tells askama not to escape it again.
///
/// It is HTML, so it goes between tags and never inside an attribute: a `<time>` element in an
/// `aria-label` or a `title` breaks the markup. Use [`absolute`](Self::absolute) there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TimeView {
    iso: String,
    title: String,
    absolute: String,
    label: String,
    now: String,
}

impl TimeView {
    /// The absolute text, for the places a `<time>` element can't go, such as an `aria-label`.
    pub(super) fn absolute(&self) -> &str {
        &self.absolute
    }
}

impl fmt::Display for TimeView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<time datetime=\"")?;
        Html.write_escaped_str(&mut *f, &self.iso)?;
        f.write_str("\" title=\"")?;
        Html.write_escaped_str(&mut *f, &self.title)?;
        f.write_str("\" data-absolute=\"")?;
        Html.write_escaped_str(&mut *f, &self.absolute)?;
        f.write_str("\" data-now=\"")?;
        Html.write_escaped_str(&mut *f, &self.now)?;
        f.write_str("\">")?;
        Html.write_escaped_str(&mut *f, &self.label)?;
        f.write_str("</time>")
    }
}

impl HtmlSafe for TimeView {}

/// A sentence with times in it, for the places where a time is part of a line of text: the text is
/// escaped as it is added, and each time is a [`TimeView`]. Like [`TimeView`] it is [`HtmlSafe`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Sentence(String);

impl Sentence {
    /// An empty sentence.
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Whether nothing has been added.
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds `text`, escaped.
    pub(super) fn text(mut self, text: &str) -> Self {
        Html.write_escaped_str(&mut self.0, text)
            .expect("writing to a String");
        self
    }

    /// Adds a time.
    pub(super) fn time(mut self, time: &TimeView) -> Self {
        use fmt::Write as _;
        write!(self.0, "{time}").expect("writing to a String");
        self
    }

    /// The sentence as markup, for tests.
    #[cfg(test)]
    pub(super) fn as_html(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Sentence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl HtmlSafe for Sentence {}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;

    use super::*;
    use crate::time_format::{DateFormat, TimeFormat};

    fn times(zone: &str, now: &str) -> Times {
        Times::new(
            TimeStyle::new(
                TimeZone::get(zone).unwrap(),
                DateFormat::default(),
                TimeFormat::default(),
            ),
            now.parse().unwrap(),
        )
    }

    #[test]
    fn a_recent_time_reads_relative_and_carries_its_absolute_text() {
        let times = times("America/Los_Angeles", "2026-11-25T05:10:09Z");
        assert_eq!(
            times
                .show("2026-11-25T05:05:09Z".parse().unwrap())
                .to_string(),
            "<time datetime=\"2026-11-25T05:05:09Z\" title=\"2026-11-24 21:05:09 -08:00\" \
             data-absolute=\"24 Nov 26 9:05 pm\" data-now=\"2026-11-25T05:10:09Z\">5 minutes ago</time>"
        );
    }

    #[test]
    fn an_old_time_reads_absolute_and_a_utc_zone_says_utc() {
        let times = times("UTC", "2026-12-25T00:00:00Z");
        assert_eq!(
            times
                .show("2026-11-24T21:05:09Z".parse().unwrap())
                .to_string(),
            "<time datetime=\"2026-11-24T21:05:09Z\" title=\"2026-11-24 21:05:09 UTC\" \
             data-absolute=\"24 Nov 26 9:05 pm\" data-now=\"2026-12-25T00:00:00Z\">24 Nov 26 9:05 pm</time>"
        );
    }

    #[test]
    fn a_sentence_escapes_its_text_and_keeps_its_times() {
        let times = times("UTC", "2026-11-24T21:10:09Z");
        let at = times.show("2026-11-24T21:05:09Z".parse().unwrap());
        let sentence = Sentence::new()
            .text("works <until> ")
            .time(&at)
            .text(", once");
        assert_eq!(
            sentence.as_html(),
            format!("works &#60;until&#62; {at}, once")
        );
    }
}
