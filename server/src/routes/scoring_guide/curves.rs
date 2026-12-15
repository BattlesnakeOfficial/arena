use super::MIN_GAMES_FOR_RANKING;
use crate::models::global_ranking::{
    GlobalRankingEntry, format_score, get_global_players_paginated,
};
use maud::{Markup, html};

#[derive(sqlx::FromRow)]
struct Board {
    name: String,
    scores: Vec<f64>,
    med: f64,
    p90: f64,
    top: f64,
}

pub(super) async fn load(pool: &sqlx::PgPool) -> cja::Result<Markup> {
    let boards=sqlx::query_as::<_,Board>("SELECT a.name,
        COALESCE(array_agg(f.best_score ORDER BY f.best_score) FILTER (WHERE f.user_id IS NOT NULL),'{}') scores,
        COALESCE(max(f.med),0) med, COALESCE(max(f.p90),0) p90, COALESCE(max(f.pts),0) top
        FROM global_active_boards() a LEFT JOIN global_board_field($1) f USING (leaderboard_id)
        GROUP BY a.leaderboard_id,a.name ORDER BY a.leaderboard_id")
        .bind(MIN_GAMES_FOR_RANKING).fetch_all(pool).await?;
    let leaders = get_global_players_paginated(pool, 0, 1).await?;
    Ok(html! {
        div class="grade-charts" {
            @for board in boards { figure {
                figcaption { (board.name) " · " (board.scores.len()) " ranked players" }
                (histogram(&board))
            } }
        }
        @if let Some(first)=leaders.first(){ (bar(first)) }
    })
}

struct Layout {
    bins: [usize; 16],
    ticks: Vec<(f64, f64, f64)>, // score, grade, x
    floor: Option<f64>,
}

fn layout(b: &Board) -> Option<Layout> {
    let lo = *b.scores.first()?;
    let hi = *b.scores.last()?;
    let x = |s: f64| {
        if hi == lo {
            150.
        } else {
            30. + 240. * (s - lo) / (hi - lo)
        }
    };
    let mut bins = [0; 16];
    for &s in &b.scores {
        bins[(((x(s) - 30.) / 15.) as usize).min(15)] += 1;
    }
    let mut ticks = vec![(b.med, 50., x(b.med))];
    let mut floor = None;
    if b.p90 > b.med {
        let zero = b.med - 1.25 * (b.p90 - b.med);
        if zero >= lo {
            floor = Some(x(zero));
            ticks.insert(0, (zero, 0., x(zero)));
        }
        ticks.push((b.p90, 90., x(b.p90)));
        if hi > b.p90 {
            ticks.push((hi, b.top, x(hi)));
        }
    }
    Some(Layout { bins, ticks, floor })
}

// Fan crowded markers out to ordered columns shared by both axes.
// Reserve room at the edges for the axis titles and the uncapped top.
fn label_positions(ticks: &[(f64, f64, f64)]) -> Vec<f64> {
    let mut left = 58.;
    ticks
        .iter()
        .enumerate()
        .map(|(i, &(_, _, x))| {
            let right = 256. - 60. * (ticks.len() - i - 1) as f64;
            let center = x.max(left).min(right);
            left = center + 60.;
            center
        })
        .collect()
}

fn histogram(b: &Board) -> Markup {
    let Some(l) = layout(b) else {
        return html! {p{"No ranked players yet"}};
    };
    let tied = b.med == b.p90;
    let label = format!(
        "{}: {} ranked players; median score {} = grade 50; top-10% line {} = grade {}",
        b.name,
        b.scores.len(),
        format_score(b.med),
        format_score(b.p90),
        if tied { 50 } else { 90 }
    );
    let peak = *l.bins.iter().max().unwrap() as f64;
    html! {
        svg viewBox="0 0 300 202" role="img" aria-label=(label) fill="currentColor" font-size="14" {
            @if let Some(end)=l.floor {rect x="30" y="38" width=(end-30.) height="68" fill="var(--muted)" opacity="0.25" {}}
            @for (i,n) in l.bins.iter().enumerate(){
                @let h=65.* *n as f64/peak;
                rect x=(30+i*15) y=(106.-h) width="14" height=(h) fill="var(--pink)" opacity="0.7" {}
            }
            text x="10" y="14" {"median = 50"}
            @if !tied {text x="290" y="32" text-anchor="end" {"top 10% = 90"}}
            @for (&(s,g,x),center) in l.ticks.iter().zip(label_positions(&l.ticks)){

                @let start=if g==50.{18}else if g==90.{35}else{106};
                line x1=(x) x2=(x) y1=(start) y2="111" stroke="currentColor" {}
                @if start<106 {line x1=(if g==50.{10}else{290}) x2=(x) y1=(start) y2=(start) stroke="currentColor" {}}
                line x1=(x) x2=(center) y1="111" y2="133" stroke="currentColor" {}
                text x=(center) y="149" text-anchor="middle" {(format_score(s))}
                text x=(center) y="190" text-anchor="middle" {
                    @if s==*b.scores.last().unwrap() && !tied {(format_score(g))} @else {(g)}
                }
            }
            line x1="30" x2="270" y1="163" y2="163" stroke="var(--muted)" {}
            text transform="translate(12 158) rotate(-90)" {"Score"}
            text transform="translate(12 200) rotate(-90)" {"Grade"}
        }
        @if tied {p{"Everyone on this board gets 50"}}
        @if l.floor.is_some(){p{"grades below this point are 0"}}
    }
}

fn segments(grades: &[f64]) -> impl Iterator<Item = (f64, f64)> + '_ {
    grades.iter().scan(0., |x, g| {
        let start = *x;
        *x += g;
        Some((start, *g))
    })
}

fn bar(first: &GlobalRankingEntry) -> Markup {
    let score = &first.score;
    let total = score.display_total();
    let labels = score.board_labels().collect::<Vec<_>>().join(" · ");
    html! {
        h3 class="grade-leader" {"#1 " a href={"/users/"(first.username)"/"(score.user_id)} {(first.public_name)}}
        svg class="grade-bar" role="img" aria-label={ (first.public_name) ": " (labels) " = " (total) }
            viewBox={"0 0 " (score.total_score) " 20"} preserveAspectRatio="none" height="28" {
            @for (i,(x,w)) in segments(&score.best_scores).enumerate(){
                rect x=(x) width=(w) height="20" fill=(["var(--pink)","var(--muted)","currentColor","var(--pink-deep)"][i%4]) {
                    title {(score.board_names[i]) " " (format_score(w))}
                }
            }
        }
        (super::super::users::render_board_breakdown(score))
        strong {(total)}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crowded_labels_keep_marker_order() {
        let ticks = [
            (0., 0., 30.),
            (5., 50., 31.2),
            (9., 90., 32.16),
            (1000., 10000., 270.),
        ];
        assert_eq!(label_positions(&ticks), [58., 118., 178., 256.]);
    }

    #[test]
    fn repeated_scores_render_a_taller_bin() {
        let board = Board {
            name: String::new(),
            scores: vec![10., 20., 30., 30., 40., 100.],
            med: 30.,
            p90: 70.,
            top: 120.,
        };
        assert_eq!(
            layout(&board).unwrap().bins,
            [1, 1, 0, 2, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
        );
        let svg = histogram(&board).into_string();
        let height_at = |x: usize| {
            svg.split_once(&format!(r#"<rect x="{x}""#))
                .unwrap()
                .1
                .split_once("height=\"")
                .unwrap()
                .1
                .split_once('"')
                .unwrap()
                .0
                .parse::<f64>()
                .unwrap()
        };
        let singleton = height_at(30);
        assert!(singleton > 0.);
        assert_eq!(height_at(75), 2. * singleton);
    }

    #[test]
    fn field_geometry() {
        let mut b = Board {
            name: String::new(),
            scores: vec![],
            med: 5.,
            p90: 5.,
            top: 50.,
        };
        assert!(layout(&b).is_none());
        for scores in [vec![5.], vec![5.; 3], vec![1., 5., 5., 5.]] {
            b.scores = scores;
            let l = layout(&b).unwrap();
            assert_eq!(l.ticks.len(), 1);
            assert_eq!(l.bins.iter().sum::<usize>(), b.scores.len());
            assert!(l.floor.is_none());
        }
        b.scores = vec![10., 20., 30., 40., 100.];
        b.med = 30.;
        b.p90 = 76.;
        b.top = 50. + 2800. / 46.;
        let l = layout(&b).unwrap();
        assert!(l.floor.is_none());
        assert_eq!(
            l.ticks.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(),
            [(30., 50.), (76., 90.), (100., b.top)]
        );
        assert_eq!(l.bins, [1, 1, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert!((b.top - 110.87).abs() < 0.005);
        b.scores = vec![0., 50., 60., 70., 80.];
        b.med = 60.;
        b.top = 100.;
        let l = layout(&b).unwrap();
        assert_eq!(l.floor, Some(150.));
        assert_eq!(l.ticks[0], (40., 0., 150.));
        assert_eq!(l.ticks[3], (80., 100., 270.));
        assert_eq!(
            segments(&[110.5, 50.]).collect::<Vec<_>>(),
            [(0., 110.5), (110.5, 50.)]
        );
    }
}
