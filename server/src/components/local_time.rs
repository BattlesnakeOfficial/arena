//! Timestamps shown in the viewer's own timezone.
//!
//! The server only knows UTC, so it renders an explicitly labelled UTC
//! fallback ("2026-12-12 19:24 UTC") and tags the element with the instant.
//! `local-time.js` (loaded on every page) rewrites the text into the
//! browser's timezone in the same shape, and keeps the UTC value in the
//! hover title. Without JS the reader still sees an unambiguous time.

use chrono::{DateTime, SecondsFormat, Utc};
use maud::{Markup, html};

/// Shape of a localized timestamp. The `data-local-style` value is the
/// contract with `frontend/src/local-time.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalTimeStyle {
    /// `2026-12-12 19:24`
    DateTime,
    /// `Dec 12 19:24`
    Short,
    /// `Dec 12` with the time in a trailing `span.sub` (stacked table cell).
    Split,
    /// `Dec 12`
    Date,
}

impl LocalTimeStyle {
    pub fn as_attr(self) -> &'static str {
        match self {
            Self::DateTime => "datetime",
            Self::Short => "short",
            Self::Split => "split",
            Self::Date => "date",
        }
    }
}

/// The instant as the `data-local-time` / `datetime` attribute value.
pub fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The UTC fallback text for `style`, without the split's markup.
pub fn utc_text(t: DateTime<Utc>, style: LocalTimeStyle) -> String {
    match style {
        LocalTimeStyle::DateTime => t.format("%Y-%m-%d %H:%M UTC").to_string(),
        LocalTimeStyle::Short | LocalTimeStyle::Split => t.format("%b %-d %H:%M UTC").to_string(),
        LocalTimeStyle::Date => t.format("%b %-d UTC").to_string(),
    }
}

/// A `<time>` element that `local-time.js` converts to the viewer's timezone.
pub fn local_time(t: DateTime<Utc>, style: LocalTimeStyle) -> Markup {
    let iso = iso(t);
    html! {
        time datetime=(iso) data-local-time=(iso) data-local-style=(style.as_attr())
            title=(t.format("%Y-%m-%d %H:%M UTC")) {
            @if style == LocalTimeStyle::Split {
                (t.format("%b %-d"))
                span class="sub" { (t.format("%H:%M UTC")) }
            } @else {
                (utc_text(t, style))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 9, 14, 5, 0).unwrap()
    }

    #[test]
    fn datetime_style_labels_utc_and_carries_the_instant() {
        let html = local_time(at(), LocalTimeStyle::DateTime).into_string();
        assert!(
            html.contains(r#"datetime="2026-12-09T14:05:00Z""#),
            "{html}"
        );
        assert!(
            html.contains(r#"data-local-time="2026-12-09T14:05:00Z""#),
            "{html}"
        );
        assert!(html.contains(r#"data-local-style="datetime""#), "{html}");
        assert!(html.contains(">2026-12-09 14:05 UTC<"), "{html}");
    }

    #[test]
    fn split_style_keeps_the_stacked_sub_span() {
        let html = local_time(at(), LocalTimeStyle::Split).into_string();
        assert!(html.contains(r#"data-local-style="split""#), "{html}");
        assert!(
            html.contains(r#">Dec 9<span class="sub">14:05 UTC</span>"#),
            "{html}"
        );
    }

    #[test]
    fn short_text_is_labelled_utc() {
        assert_eq!(utc_text(at(), LocalTimeStyle::Short), "Dec 9 14:05 UTC");
    }

    #[test]
    fn date_text_is_labelled_utc() {
        assert_eq!(utc_text(at(), LocalTimeStyle::Date), "Dec 9 UTC");
    }
}
