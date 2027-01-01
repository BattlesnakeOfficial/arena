//! Owner-only banners for a snake we keep off AWS until its pin ends
//! (DEV-3656). They never name a backend or its URL.

use maud::{Markup, html};

use crate::{
    components::local_time::{LocalTimeStyle, local_time},
    proxy_backend::MovingSnake,
};

/// The banner on the snake's own profile, with the button that moves its real
/// games to AWS, or back.
pub fn full(snake: &MovingSnake) -> Markup {
    let name = &snake.name;
    let date = local_time(snake.ends_at, LocalTimeStyle::Short);
    html! {
        div class="form-error snake-moving" {
            @if snake.on_aws {
                p { strong { (name) " is on AWS now" } }
                p {
                    "New games and health checks call " (name) " from AWS. If it has trouble there, you can move it back to Google Cloud until "
                    (date) ". After that it stays on AWS."
                }
                form action={"/battlesnakes/"(snake.battlesnake_id)"/move-to-google-cloud"} method="post" {
                    button type="submit" class="btn solid sm" { "Move " (name) " back to Google Cloud" }
                }
            } @else {
                p { strong { (name) " is having trouble with our move to AWS" } }
                p {
                    "We're moving the servers that call your snake from Google Cloud to AWS. When we called "
                    (name) " from AWS, it had more errors or timeouts than usual, so we've kept it on Google Cloud for now. On "
                    (date) " it moves to AWS too, even if the problem is still there."
                }
                p {
                    "We can't tell for sure what's wrong. If your snake is behind Cloudflare, its bot protection may be blocking or slowing down calls from AWS. For one other snake, turning off the Cloudflare proxy (DNS only) fixed it."
                }
                p {
                    "To check a fix, run Test Snake, which already calls " (name)
                    " from AWS. Then move its real games over. You can move it back any time before "
                    (date) "."
                }
                form action={"/battlesnakes/"(snake.battlesnake_id)"/move-to-aws"} method="post" {
                    button type="submit" class="btn solid sm" { "Move " (name) " to AWS now" }
                }
            }
        }
    }
}

/// One banner for all of the owner's snakes that aren't on AWS yet, or nothing.
pub fn short(snakes: &[MovingSnake]) -> Markup {
    let waiting: Vec<&MovingSnake> = snakes.iter().filter(|snake| !snake.on_aws).collect();
    html! {
        @match waiting.as_slice() {
            [] => {}
            [snake] => {
                div class="form-error snake-moving" {
                    "We're moving to AWS, and " (profile_link(snake))
                    " is having trouble there. Please take a look before "
                    (local_time(snake.ends_at, LocalTimeStyle::Short)) "."
                }
            }
            several => {
                div class="form-error snake-moving" {
                    "We're moving to AWS, and these snakes are having trouble there. Please take a look before the date next to each one:"
                    ul {
                        @for snake in several {
                            li {
                                (profile_link(snake)) ": "
                                (local_time(snake.ends_at, LocalTimeStyle::Short))
                            }
                        }
                    }
                }
            }
        }
    }
}

fn profile_link(snake: &MovingSnake) -> Markup {
    html! { a href={"/battlesnakes/"(snake.battlesnake_id)"/profile"} { (snake.name) } }
}
