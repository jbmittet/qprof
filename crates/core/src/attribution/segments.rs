use super::{AttributedRegion, Attribution, ByteSpan};

pub fn plain_query_lines(sql: &str) -> Vec<String> {
    sql.split('\n').map(str::to_string).collect()
}

/// A run of query text, tagged with the plan step it is attributed to.
/// Presentation (colors) is left to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub step: Option<usize>,
}

impl Segment {
    /// Untagged text.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            step: None,
        }
    }

    /// Text attributed to 1-based plan step `step`.
    pub fn step(text: impl Into<String>, step: usize) -> Self {
        Self {
            text: text.into(),
            step: Some(step),
        }
    }
}

/// Split the query into lines of segments, tagging attributed regions with
/// their primary plan step.
pub fn query_segments(sql: &str, attribution: &Attribution) -> Vec<Vec<Segment>> {
    let plain = plain_query_lines(sql);
    if attribution.regions.is_empty() {
        return plain
            .into_iter()
            .map(|text| vec![Segment::plain(text)])
            .collect();
    }
    let mut lines = Vec::with_capacity(plain.len());
    let mut line_start = 0usize;
    for text in &plain {
        let line_end = line_start + text.len();
        let mut spans = Vec::new();
        let mut cursor = line_start;
        let mut regions: Vec<&AttributedRegion> = attribution
            .regions
            .iter()
            .filter(|region| {
                region.span.overlaps(ByteSpan {
                    start: line_start,
                    end: line_end,
                })
            })
            .collect();
        regions.sort_by_key(|region| region.span.start);
        for region in regions {
            let start = region.span.start.max(line_start);
            let end = region.span.end.min(line_end);
            if start >= end {
                continue;
            }
            if start > cursor {
                spans.push(Segment::plain(&sql[cursor..start]));
            }
            spans.push(Segment {
                text: sql[start..end].to_string(),
                step: region.primary_step,
            });
            cursor = cursor.max(end);
        }
        if cursor < line_end {
            spans.push(Segment::plain(&sql[cursor..line_end]));
        }
        if spans.is_empty() {
            spans.push(Segment::plain(text));
        }
        lines.push(spans);
        line_start = line_end + 1;
    }
    lines
}

