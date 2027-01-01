use maud::{Markup, html};

pub const URL_MASK: &str = "••••••••••••";

/// Renders a masked URL that reveals itself as plain text when clicked.
pub fn secret_url(url: &str) -> Markup {
    render_secret_url(url, false, false)
}

/// Renders a masked URL that reveals itself as an external link when clicked.
pub fn secret_url_link(url: &str) -> Markup {
    render_secret_url(url, true, false)
}

/// Plain-text variant for rows that are themselves an anchor or label: the
/// mask is a span so it can live inside that interactive ancestor.
pub fn secret_url_inline(url: &str) -> Markup {
    render_secret_url(url, false, true)
}

fn render_secret_url(url: &str, link: bool, inline: bool) -> Markup {
    html! {
        span class="secret-url" {
            @if inline {
                span class="secret-url-mask" role="button" tabindex="0"
                    data-secret-url-toggle title="Show server URL" aria-label="Show server URL" {
                    (URL_MASK)
                }
            } @else {
                button type="button" class="secret-url-mask" data-secret-url-toggle
                    title="Show server URL" aria-label="Show server URL" {
                    (URL_MASK)
                }
            }
            @if link {
                a class="secret-url-value" data-secret-url-value href=(url)
                    target="_blank" rel="noopener" hidden {
                    (url)
                }
            } @else {
                span class="secret-url-value" data-secret-url-value hidden {
                    (url)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://192.168.1.10:8080/move?token=secret";

    #[test]
    fn plain_renders_button_and_plain_value() {
        let out = secret_url(URL).into_string();

        assert!(out.contains(r#"<button type="button" class="secret-url-mask""#));
        assert!(out.contains(r#"<span class="secret-url-value" data-secret-url-value hidden>"#));
        assert!(!out.contains("<a "));
        assert!(out.contains(URL));
    }

    #[test]
    fn link_renders_external_anchor() {
        let out = secret_url_link(URL).into_string();

        assert!(out.contains(r#"<a class="secret-url-value" data-secret-url-value"#));
        assert!(out.contains(&format!(r#"href="{URL}""#)));
        assert!(out.contains(r#"target="_blank" rel="noopener" hidden>"#));
    }

    #[test]
    fn inline_renders_span_toggle() {
        let out = secret_url_inline(URL).into_string();

        assert!(out.contains(r#"<span class="secret-url-mask" role="button" tabindex="0""#));
        assert!(!out.contains("<button"));
    }

    #[test]
    fn escapes_untrusted_url_characters() {
        let out = secret_url(r#"https://example.com/<script>&x=1"#).into_string();

        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
        assert!(out.contains("&amp;x=1"));
    }
}
