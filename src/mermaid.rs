//! Mermaid diagrams, laid out and turned into SVG for the gallery.
//!
//! The renderer reserves corridors for edge labels while it routes. Those
//! corridors force long detours, and the renderer then draws the labels above
//! their anchor without checking the nodes. On a top-down flowchart the result
//! is a tangle of loops and labels hidden under node boxes.
//!
//! This module keeps the renderer's node layout, replaces each edge with the
//! shortest path that misses the nodes, and places the labels beside those
//! paths. A visible label box then separates the text from the edge, as
//! mermaid.js draws it.

use std::collections::HashMap;

use mermaid_rs_renderer::{
    DiagramKind, EdgeLayout, Layout, NodeLayout, RenderOptions, compute_layout,
    parse_mermaid_strict, render_svg,
};

type Point = (f32, f32);
type Rect = (f32, f32, f32, f32);

/// The padding the renderer puts around a flowchart edge label.
const LABEL_PAD_X: f32 = 4.5;
const LABEL_PAD_Y: f32 = 2.2;

/// The edge label background of mermaid.js's default theme.
const LABEL_BACKGROUND: &str = "#e8e8e8";

/// A label is hidden when a node covers at least this much of its text.
const HIDDEN_AREA: f32 = 1.0;

/// Labels that overlap by at least this much are moved apart.
const CLASH_AREA: f32 = 1.0;

/// How far apart the anchor search samples an edge, in pixels.
const SAMPLE_STEP: f32 = 6.0;
const MAX_SAMPLES: usize = 400;

/// How far a label sits from its edge when it needs room beside it.
const LABEL_OFFSET: f32 = 8.0;

/// The space left around the diagram's content.
const CANVAS_MARGIN: f32 = 8.0;

/// A simplified edge keeps this far from a node it does not touch.
const EDGE_PAD: f32 = 3.0;

/// How far a routing channel runs beside a node.
const CHANNEL_GAP: f32 = 8.0;

/// How many routing channels an edge compares, nearest first.
const MAX_CHANNELS: usize = 12;

/// One bend costs this much when comparing two paths.
const BEND_PENALTY: f32 = 20.0;

/// Entering a node through the wrong side costs this much.
const PORT_PENALTY: f32 = 30.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

/// The SVG for a mermaid diagram, with every edge label readable.
pub fn svg(source: &str) -> Result<String, String> {
    let parsed = parse_mermaid_strict(source)
        .map_err(|error| format!("revu cannot draw this diagram ({error})"))?;
    let mut options = RenderOptions::modern();
    let mut layout = compute_layout(&parsed.graph, &options.theme, &options.layout);
    if layout.kind != DiagramKind::Flowchart {
        return Ok(render_svg(&layout, &options.theme, &options.layout));
    }
    simplify_paths(&mut layout);
    reanchor_labels(&mut layout);
    place_labels(&mut layout);
    fit_canvas(&mut layout);
    options.theme.edge_label_background = LABEL_BACKGROUND.to_string();
    let svg = render_svg(&layout, &options.theme, &options.layout);
    Ok(show_label_backgrounds(&svg))
}

/// Replaces each routed edge with the shortest orthogonal path that misses the
/// nodes. A diagram with subgraphs keeps the renderer's routes, since a direct
/// path could cut a subgraph boundary.
fn simplify_paths(layout: &mut Layout) {
    if layout.kind != DiagramKind::Flowchart || !layout.subgraphs.is_empty() {
        return;
    }
    let nodes: Vec<(String, Rect)> = layout
        .nodes
        .iter()
        .filter(|(_, node)| !node.hidden)
        .map(|(id, node)| (id.clone(), node_rect(node)))
        .collect();
    let by_id: HashMap<&str, Rect> = nodes
        .iter()
        .map(|(id, rect)| (id.as_str(), *rect))
        .collect();
    let mut channels_x = Vec::new();
    let mut channels_y = Vec::new();
    for (_, rect) in &nodes {
        channels_x.push(rect.0 - CHANNEL_GAP);
        channels_x.push(rect.0 + rect.2 + CHANNEL_GAP);
        channels_y.push(rect.1 - CHANNEL_GAP);
        channels_y.push(rect.1 + rect.3 + CHANNEL_GAP);
    }
    for edge in &mut layout.edges {
        let routed = edge.points.clone();
        let (Some(&start), Some(&end)) = (routed.first(), routed.last()) else {
            continue;
        };
        let (Some(source_rect), Some(target_rect)) =
            (by_id.get(edge.from.as_str()), by_id.get(edge.to.as_str()))
        else {
            continue;
        };
        let source_vertical = matches!(port_side(start, *source_rect), Side::Top | Side::Bottom);
        let target_vertical = matches!(port_side(end, *target_rect), Side::Top | Side::Bottom);
        let mut best = (path_score(&routed), routed.clone());
        for candidate in edge_candidates(&routed, &channels_x, &channels_y) {
            let candidate = dedupe(candidate);
            if candidate.len() < 2 {
                continue;
            }
            if !valid_path(&candidate, &nodes, &edge.from, &edge.to) {
                continue;
            }
            let mut score = path_score(&candidate);
            if first_vertical(&candidate) != source_vertical {
                score += PORT_PENALTY;
            }
            if last_vertical(&candidate) != target_vertical {
                score += PORT_PENALTY;
            }
            if score < best.0 {
                best = (score, candidate);
            }
        }
        edge.points = best.1;
    }
}

/// Paths that start and end at the routed endpoints and turn only at right
/// angles. The nearest node channels are the candidates for the middle legs.
fn edge_candidates(routed: &[Point], channels_x: &[f32], channels_y: &[f32]) -> Vec<Vec<Point>> {
    let Some(&start) = routed.first() else {
        return Vec::new();
    };
    let Some(&end) = routed.last() else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if (start.0 - end.0).abs() < 0.5 || (start.1 - end.1).abs() < 0.5 {
        candidates.push(vec![start, end]);
    }
    candidates.push(vec![start, (start.0, end.1), end]);
    candidates.push(vec![start, (end.0, start.1), end]);
    let xs = nearest_channels(channels_x, (start.0 + end.0) / 2.0);
    let ys = nearest_channels(channels_y, (start.1 + end.1) / 2.0);
    for x in &xs {
        candidates.push(vec![start, (*x, start.1), (*x, end.1), end]);
    }
    for y in &ys {
        candidates.push(vec![start, (start.0, *y), (end.0, *y), end]);
    }
    for x in &xs {
        for y in &ys {
            candidates.push(vec![start, (*x, start.1), (*x, *y), (end.0, *y), end]);
            candidates.push(vec![start, (start.0, *y), (*x, *y), (*x, end.1), end]);
        }
    }
    candidates
}

fn nearest_channels(channels: &[f32], center: f32) -> Vec<f32> {
    let mut nearest = channels.to_vec();
    nearest.sort_by(|left, right| (left - center).abs().total_cmp(&(right - center).abs()));
    nearest.truncate(MAX_CHANNELS);
    nearest.push(center);
    nearest
}

/// True when no segment crosses a node it does not start or end at.
fn valid_path(points: &[Point], nodes: &[(String, Rect)], source: &str, target: &str) -> bool {
    for (index, segment) in points.windows(2).enumerate() {
        let first = index == 0;
        let last = index + 1 == points.len() - 1;
        for (id, rect) in nodes {
            if first && id == source {
                continue;
            }
            if last && id == target {
                continue;
            }
            if segment_hits([segment[0], segment[1]], *rect) {
                return false;
            }
        }
    }
    true
}

fn segment_hits(segment: [Point; 2], rect: Rect) -> bool {
    let (x1, y1) = segment[0];
    let (x2, y2) = segment[1];
    let left = rect.0 - EDGE_PAD;
    let top = rect.1 - EDGE_PAD;
    let right = rect.0 + rect.2 + EDGE_PAD;
    let bottom = rect.1 + rect.3 + EDGE_PAD;
    if (x1 - x2).abs() < 0.01 {
        let low = y1.min(y2);
        let high = y1.max(y2);
        x1 >= left && x1 <= right && high >= top && low <= bottom
    } else if (y1 - y2).abs() < 0.01 {
        let low = x1.min(x2);
        let high = x1.max(x2);
        y1 >= top && y1 <= bottom && high >= left && low <= right
    } else {
        true
    }
}

fn port_side(point: Point, rect: Rect) -> Side {
    let distances = [
        ((point.1 - rect.1).abs(), Side::Top),
        ((rect.1 + rect.3 - point.1).abs(), Side::Bottom),
        ((point.0 - rect.0).abs(), Side::Left),
        ((rect.0 + rect.2 - point.0).abs(), Side::Right),
    ];
    distances
        .iter()
        .min_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, side)| *side)
        .unwrap_or(Side::Bottom)
}

fn first_vertical(points: &[Point]) -> bool {
    (points[0].0 - points[1].0).abs() < 0.01
}

fn last_vertical(points: &[Point]) -> bool {
    (points[points.len() - 2].0 - points[points.len() - 1].0).abs() < 0.01
}

fn dedupe(points: Vec<Point>) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::new();
    for point in points {
        let duplicate = out.last().is_some_and(|last| {
            (last.0 - point.0).abs() <= 0.01 && (last.1 - point.1).abs() <= 0.01
        });
        if !duplicate {
            out.push(point);
        }
    }
    out
}

fn path_score(points: &[Point]) -> f32 {
    polyline_length(points) + BEND_PENALTY * bends(points) as f32
}

fn polyline_length(points: &[Point]) -> f32 {
    points
        .windows(2)
        .map(|segment| (segment[1].0 - segment[0].0).hypot(segment[1].1 - segment[0].1))
        .sum()
}

fn bends(points: &[Point]) -> usize {
    points
        .windows(3)
        .filter(|window| {
            let before = (window[1].0 - window[0].0, window[1].1 - window[0].1);
            let after = (window[2].0 - window[1].0, window[2].1 - window[1].1);
            (before.0 * after.1 - before.1 * after.0).abs() > 0.01
        })
        .count()
}

/// Moves each label to the closest point on its simplified edge.
fn reanchor_labels(layout: &mut Layout) {
    for edge in &mut layout.edges {
        let Some(anchor) = edge.label_anchor else {
            continue;
        };
        if let Some(closest) = closest_point_on_polyline(anchor, &edge.points) {
            edge.label_anchor = Some(closest);
        }
    }
}

fn closest_point_on_polyline(point: Point, points: &[Point]) -> Option<Point> {
    let mut best: Option<(Point, f32)> = None;
    for segment in points.windows(2) {
        let (start, end) = (segment[0], segment[1]);
        let (dx, dy) = (end.0 - start.0, end.1 - start.1);
        let length = dx * dx + dy * dy;
        let part = if length <= f32::EPSILON {
            0.0
        } else {
            (((point.0 - start.0) * dx + (point.1 - start.1) * dy) / length).clamp(0.0, 1.0)
        };
        let closest = (start.0 + dx * part, start.1 + dy * part);
        let distance = (point.0 - closest.0).hypot(point.1 - closest.1);
        if best.is_none_or(|(_, best_distance)| distance < best_distance) {
            best = Some((closest, distance));
        }
    }
    best.map(|(closest, _)| closest)
}

/// Moves every label that a node hides or another label covers. The search
/// walks the label's own edge and its two sides, so a wide label can step
/// aside instead of landing on a neighbour.
fn place_labels(layout: &mut Layout) {
    let nodes: Vec<Rect> = layout
        .nodes
        .values()
        .filter(|node| !node.hidden)
        .map(node_rect)
        .collect();
    let originals: Vec<Option<Rect>> = layout.edges.iter().map(text_rect).collect();
    let anchors: Vec<Option<Point>> = layout.edges.iter().map(|edge| edge.label_anchor).collect();
    let mut moving: Vec<usize> = originals
        .iter()
        .enumerate()
        .filter_map(|(index, rect)| {
            let rect = (*rect)?;
            let hidden = hidden_area(rect, &nodes) > HIDDEN_AREA;
            let clash = originals.iter().enumerate().any(|(other, other_rect)| {
                other != index
                    && (*other_rect)
                        .is_some_and(|other_rect| overlap(rect, other_rect) > CLASH_AREA)
            });
            (hidden || clash || outside(rect, layout)).then_some(index)
        })
        .collect();
    if moving.is_empty() {
        return;
    }

    // The most hidden label moves first, so it gets the best free point.
    moving.sort_by(|left, right| {
        let area = |index: usize| {
            originals[index]
                .map(|rect| hidden_area(rect, &nodes))
                .unwrap_or(0.0)
        };
        area(*right).total_cmp(&area(*left))
    });

    let mut placed = originals.clone();
    for &index in &moving {
        placed[index] = None;
    }
    for &index in &moving {
        let Some(original) = anchors[index] else {
            continue;
        };
        if let Some((anchor, rect)) = best_anchor(&layout.edges[index], original, &nodes, &placed) {
            placed[index] = Some(rect);
            layout.edges[index].label_anchor = Some(anchor);
        } else {
            placed[index] = originals[index];
        }
    }

    // A label placed early can block a better spot for a later one. Resolve the
    // moved labels twice more, each time against the others' latest positions.
    for _ in 0..2 {
        for &index in &moving {
            let Some(original) = anchors[index] else {
                continue;
            };
            let current = placed[index];
            placed[index] = None;
            let Some((anchor, candidate)) =
                best_anchor(&layout.edges[index], original, &nodes, &placed)
            else {
                placed[index] = current;
                continue;
            };
            let current_cost = current
                .map(|rect| cost(rect, center_of(rect), original, &nodes, &placed))
                .unwrap_or(f32::INFINITY);
            let candidate_cost = cost(candidate, anchor, original, &nodes, &placed);
            if candidate_cost + 0.5 < current_cost {
                layout.edges[index].label_anchor = Some(anchor);
                placed[index] = Some(candidate);
            } else {
                placed[index] = current;
            }
        }
    }
}

/// The best place for a label: least node overlap, then least overlap with
/// other labels, then the closest to where it was.
fn best_anchor(
    edge: &EdgeLayout,
    original: Point,
    nodes: &[Rect],
    placed: &[Option<Rect>],
) -> Option<(Point, Rect)> {
    let mut best: Option<(Point, Rect, f32)> = None;
    for center in anchor_candidates(edge) {
        let Some(rect) = text_rect_at(edge, center) else {
            continue;
        };
        if rect.0 < 0.0 || rect.1 < 0.0 {
            continue;
        }
        let cost = cost(rect, center, original, nodes, placed);
        if best.is_none_or(|(_, _, best_cost)| cost < best_cost) {
            best = Some((center, rect, cost));
        }
    }
    best.map(|(center, rect, _)| (center, rect))
}

/// Points on the edge, plus the same points beside the edge.
fn anchor_candidates(edge: &EdgeLayout) -> Vec<Point> {
    let Some(label) = edge.label.as_ref() else {
        return Vec::new();
    };
    let total = polyline_length(&edge.points);
    let step = (total / MAX_SAMPLES as f32).max(SAMPLE_STEP);
    let offset_x = label.width / 2.0 + LABEL_OFFSET;
    let offset_y = label.height / 2.0 + LABEL_OFFSET;
    let mut candidates = Vec::new();
    for segment in edge.points.windows(2) {
        let (start, end) = (segment[0], segment[1]);
        let dx = end.0 - start.0;
        let dy = end.1 - start.1;
        let length = dx.hypot(dy);
        let steps = (length / step).ceil().max(1.0) as usize;
        let vertical = dx.abs() < dy.abs();
        for index in 0..=steps {
            let part = index as f32 / steps as f32;
            let center = (start.0 + dx * part, start.1 + dy * part);
            candidates.push(center);
            if vertical {
                candidates.push((center.0 - offset_x, center.1));
                candidates.push((center.0 + offset_x, center.1));
            } else {
                candidates.push((center.0, center.1 - offset_y));
                candidates.push((center.0, center.1 + offset_y));
            }
        }
    }
    candidates
}

fn cost(
    rect: Rect,
    center: Point,
    original: Point,
    nodes: &[Rect],
    placed: &[Option<Rect>],
) -> f32 {
    let hidden = hidden_area(rect, nodes);
    let clashes: f32 = placed
        .iter()
        .flatten()
        .map(|other| overlap(rect, *other))
        .sum();
    let distance = ((center.0 - original.0).powi(2) + (center.1 - original.1).powi(2)).sqrt();
    hidden * 100.0 + clashes * 20.0 + distance
}

fn hidden_area(rect: Rect, nodes: &[Rect]) -> f32 {
    nodes.iter().map(|node| overlap(rect, *node)).sum()
}

fn center_of(rect: Rect) -> Point {
    (rect.0 + rect.2 / 2.0, rect.1 + rect.3 / 2.0)
}

/// Shrinks the canvas to the content, including the label boxes.
fn fit_canvas(layout: &mut Layout) {
    let mut width = 1.0f32;
    let mut height = 1.0f32;
    for node in layout.nodes.values().filter(|node| !node.hidden) {
        width = width.max(node.x + node.width);
        height = height.max(node.y + node.height);
    }
    for subgraph in &layout.subgraphs {
        width = width.max(subgraph.x + subgraph.width);
        height = height.max(subgraph.y + subgraph.height);
    }
    for edge in &layout.edges {
        for point in &edge.points {
            width = width.max(point.0);
            height = height.max(point.1);
        }
        if let Some((x, y, w, h)) = padded_rect(edge) {
            width = width.max(x + w);
            height = height.max(y + h);
        }
    }
    layout.width = width + CANVAS_MARGIN;
    layout.height = height + CANVAS_MARGIN;
}

/// The renderer hides a label's background when the label is off its edge. A
/// visible box keeps the text readable over the edge, as mermaid.js draws it.
fn show_label_backgrounds(svg: &str) -> String {
    let mut shown = String::with_capacity(svg.len());
    let mut cursor = 0;
    while let Some(at) = svg[cursor..].find("<rect") {
        let start = cursor + at;
        let Some(end_of_tag) = svg[start..].find('>') else {
            break;
        };
        let end = start + end_of_tag + 1;
        shown.push_str(&svg[cursor..start]);
        let tag = &svg[start..end];
        if tag.contains("data-label-kind=\"center\"") {
            shown.push_str(&tag.replace("fill-opacity=\"0.00\"", "fill-opacity=\"0.95\""));
        } else {
            shown.push_str(tag);
        }
        cursor = end;
    }
    shown.push_str(&svg[cursor..]);
    shown
}

fn node_rect(node: &NodeLayout) -> Rect {
    (node.x, node.y, node.width, node.height)
}

/// The label's text box, without the padding around it.
fn text_rect(edge: &EdgeLayout) -> Option<Rect> {
    let label = edge.label.as_ref()?;
    let anchor = edge.label_anchor?;
    Some((
        anchor.0 - label.width / 2.0,
        anchor.1 - label.height / 2.0,
        label.width,
        label.height,
    ))
}

fn text_rect_at(edge: &EdgeLayout, center: Point) -> Option<Rect> {
    let label = edge.label.as_ref()?;
    Some((
        center.0 - label.width / 2.0,
        center.1 - label.height / 2.0,
        label.width,
        label.height,
    ))
}

/// The label's box as the renderer draws it, with padding.
fn padded_rect(edge: &EdgeLayout) -> Option<Rect> {
    let label = edge.label.as_ref()?;
    let anchor = edge.label_anchor?;
    Some((
        anchor.0 - label.width / 2.0 - LABEL_PAD_X,
        anchor.1 - label.height / 2.0 - LABEL_PAD_Y,
        label.width + LABEL_PAD_X * 2.0,
        label.height + LABEL_PAD_Y * 2.0,
    ))
}

fn outside(rect: Rect, layout: &Layout) -> bool {
    rect.0 < 0.0
        || rect.1 < 0.0
        || rect.0 + rect.2 > layout.width
        || rect.1 + rect.3 > layout.height
}

fn overlap(left: Rect, right: Rect) -> f32 {
    let width = (left.0 + left.2).min(right.0 + right.2) - left.0.max(right.0);
    let height = (left.1 + left.3).min(right.1 + right.3) - left.1.max(right.1);
    if width > 0.0 && height > 0.0 {
        width * height
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flowchart where the stock renderer puts two labels on their nodes.
    const FLOWCHART: &str = r#"flowchart TD
  A["0.1 Load refinement package"]
  B["Open-item gate (REQUIRED, before any decomposition)"]
  C["Record confirmed answers (when the open-item gate is blocked)"]
  A -->|"the locator returns a complete package"| B
  B -->|"the state is blocked, and the invocation gives no explicit instruction to build regardless of a blocked state"| C
"#;

    fn layout(source: &str) -> Layout {
        let parsed = parse_mermaid_strict(source).unwrap();
        let options = RenderOptions::modern();
        compute_layout(&parsed.graph, &options.theme, &options.layout)
    }

    fn placed(source: &str) -> Layout {
        let mut layout = layout(source);
        simplify_paths(&mut layout);
        reanchor_labels(&mut layout);
        place_labels(&mut layout);
        fit_canvas(&mut layout);
        layout
    }

    fn node_rects(layout: &Layout) -> Vec<Rect> {
        layout
            .nodes
            .values()
            .filter(|node| !node.hidden)
            .map(node_rect)
            .collect()
    }

    fn label_rects(layout: &Layout) -> Vec<Rect> {
        layout.edges.iter().filter_map(text_rect).collect()
    }

    fn worst_covered(layout: &Layout) -> f32 {
        let nodes = node_rects(layout);
        label_rects(layout)
            .iter()
            .map(|rect| hidden_area(*rect, &nodes) / (rect.2 * rect.3).max(1.0))
            .fold(0.0, f32::max)
    }

    #[test]
    fn a_label_hidden_by_a_node_is_placed_off_the_node() {
        let raw = layout(FLOWCHART);
        // The crate still hides this label at 0.3.1. If this fails after an
        // upgrade, the renderer fixed the placement and this workaround can go.
        assert!(worst_covered(&raw) > 0.1, "the fixture must hide a label");
        let placed = placed(FLOWCHART);
        assert!(worst_covered(&placed) < 0.01, "no node covers a label");
    }

    #[test]
    fn two_labels_do_not_hide_each_other() {
        let layout = placed(FLOWCHART);
        let labels = label_rects(&layout);
        for (index, label) in labels.iter().enumerate() {
            for other in labels.iter().skip(index + 1) {
                let area = (label.2 * label.3).min(other.2 * other.3).max(1.0);
                assert!(
                    overlap(*label, *other) / area < 0.05,
                    "labels overlap at {:?} and {:?}",
                    label,
                    other
                );
            }
        }
    }

    #[test]
    fn a_simplified_edge_does_not_cross_a_node() {
        let layout = placed(FLOWCHART);
        let nodes: Vec<(String, Rect)> = layout
            .nodes
            .iter()
            .filter(|(_, node)| !node.hidden)
            .map(|(id, node)| (id.clone(), node_rect(node)))
            .collect();
        for edge in &layout.edges {
            assert!(
                valid_path(&edge.points, &nodes, &edge.from, &edge.to),
                "{} -> {} crosses a node",
                edge.from,
                edge.to
            );
        }
    }

    #[test]
    fn a_simplified_edge_is_no_longer_than_the_routed_one() {
        let raw = layout(FLOWCHART);
        let placed = placed(FLOWCHART);
        let raw_score: f32 = raw.edges.iter().map(|edge| path_score(&edge.points)).sum();
        let placed_score: f32 = placed
            .edges
            .iter()
            .map(|edge| path_score(&edge.points))
            .sum();
        assert!(placed_score <= raw_score);
    }

    #[test]
    fn a_label_background_becomes_visible() {
        let svg = r#"<rect data-edge-id="edge-0" data-label-kind="center" x="1" fill-opacity="0.00"/><rect x="2" fill-opacity="0.00"/>"#;
        let shown = show_label_backgrounds(svg);
        assert!(shown.contains(r#"data-label-kind="center" x="1" fill-opacity="0.95""#));
        assert!(shown.contains(r#"<rect x="2" fill-opacity="0.00"/>"#));
    }

    #[test]
    fn a_bend_costs_more_than_a_straight_segment() {
        let straight = [(0.0, 0.0), (100.0, 0.0)];
        let bent = [(0.0, 0.0), (50.0, 0.0), (50.0, 50.0)];
        assert_eq!(bends(&straight), 0);
        assert_eq!(bends(&bent), 1);
        assert_eq!(polyline_length(&straight), 100.0);
        assert_eq!(polyline_length(&bent), 100.0);
        assert!(path_score(&bent) > path_score(&straight));
    }
}
