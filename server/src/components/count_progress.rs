//! "How far along am I?" for anything earned by reaching a count.

use maud::{Markup, html};

use crate::routes::game::view::comma_separate;

/// `current / target unit` with a bar underneath. Fits any container width
/// and any positive target. The shown count is clamped to `0..=target`; a
/// target of zero or less renders nothing.
pub fn count_progress(current: i64, target: i64, unit: &str) -> Markup {
    if target <= 0 {
        return html! {};
    }
    let current = current.clamp(0, target);
    let (shown, goal) = (comma_separate(current), comma_separate(target));
    html! {
        div class="count-progress" {
            span class="count-progress-text" { (shown) " / " (goal) " " (unit) }
            progress class="count-progress-bar" max=(target) value=(current)
                aria-label=(unit) aria-valuetext={ (shown) " of " (goal) " " (unit) } {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(current: i64, target: i64) -> String {
        count_progress(current, target, "clean sweeps").into_string()
    }

    #[test]
    fn renders_text_bar_and_accessible_value() {
        assert_eq!(
            render(3, 10),
            "<div class=\"count-progress\">\
             <span class=\"count-progress-text\">3 / 10 clean sweeps</span>\
             <progress class=\"count-progress-bar\" max=\"10\" value=\"3\" \
             aria-label=\"clean sweeps\" aria-valuetext=\"3 of 10 clean sweeps\"></progress>\
             </div>"
        );
    }

    #[test]
    fn clamps_the_count_to_the_target() {
        for (current, shown) in [(-4, 0), (0, 0), (9, 9), (10, 10), (11, 10), (5_000, 10)] {
            let html = render(current, 10);
            assert!(
                html.contains(&format!(">{shown} / 10 clean sweeps<")),
                "{current}: {html}"
            );
            assert!(
                html.contains(&format!(" max=\"10\" value=\"{shown}\"")),
                "{current}: {html}"
            );
            assert!(
                html.contains(&format!("aria-valuetext=\"{shown} of 10 clean sweeps\"")),
                "{current}: {html}"
            );
        }
    }

    #[test]
    fn separates_thousands_in_text_but_not_in_bar_attributes() {
        let html = render(1_234, 5_678_901);
        assert!(html.contains(">1,234 / 5,678,901 clean sweeps<"), "{html}");
        assert!(html.contains(" max=\"5678901\" value=\"1234\""), "{html}");
    }

    #[test]
    fn a_target_below_one_renders_nothing() {
        assert_eq!(render(3, 0), "");
        assert_eq!(render(3, -1), "");
        assert!(render(1, 1).contains("1 / 1 clean sweeps"));
    }
}
