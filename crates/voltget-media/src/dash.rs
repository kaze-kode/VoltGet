// SPDX-License-Identifier: AGPL-3.0-only
//! DASH manifests (ISO/IEC 23009-1): static MPDs, one period through
//! [`parse_mpd`], several through [`parse_mpd_periods`]; live (dynamic)
//! single-period MPDs, one reading at a time, through [`parse_mpd_live`].
//!
//! [`parse_mpd`] validates the whole manifest, including every segment
//! template and the *arithmetic* segment count of every representation, but
//! does not expand segment lists. Expansion happens in
//! [`crate::plan::plan_dash`] for the chosen representations only, so a
//! manifest with 200 representations of 100,000 segments each never
//! materialises 20 million URLs.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;

use crate::error::{malformed, redact_url, safe_token, too_large, unsupported, MediaError};
use crate::iso8601::{parse_datetime_ns, parse_duration_ns};
use crate::limits::Limits;
use crate::plan::Resource;
use crate::urls;
use crate::xml::{self, Node};

const NS_PER_SEC: u128 = 1_000_000_000;

/// A parsed static MPD with exactly one period.
#[derive(Debug, Clone, PartialEq)]
pub struct Mpd {
    /// `MPD@mediaPresentationDuration`.
    pub media_presentation_duration: Option<Duration>,
    /// Video and audio adaptation sets, in document order. Text, image and
    /// unidentifiable sets are skipped.
    pub adaptation_sets: Vec<AdaptationSet>,
    pub(crate) limits: Limits,
    /// Text (subtitle) adaptation sets, read leniently: one that cannot be
    /// read, or is protected, is left out rather than failing the MPD,
    /// because before subtitles were read at all such an MPD downloaded
    /// its video and audio, and it still must.
    pub text_sets: Vec<TextSet>,
}

/// A text (subtitle) adaptation set.
#[derive(Debug, Clone, PartialEq)]
pub struct TextSet {
    /// `lang`.
    pub language: Option<String>,
    /// `mimeType` of the set or its first representation.
    pub mime_type: Option<String>,
    /// `codecs` of the set or its first representation (`wvtt`, `stpp`).
    pub codecs: Option<String>,
    /// Representations that could be read, in document order.
    pub representations: Vec<Representation>,
}

/// A set carrying subtitles: `contentType="text"`, a `text/*` or TTML
/// mime type, or `wvtt` / `stpp` codecs.
fn is_text_set(aset: &Node) -> bool {
    let first = aset.child("Representation");
    let attr = |name: &str| aset.attr(name).or_else(|| first.and_then(|r| r.attr(name)));
    if let Some(t) = aset.attr("contentType") {
        return t == "text";
    }
    let mime = attr("mimeType").unwrap_or("");
    let codecs = attr("codecs").unwrap_or("").to_ascii_lowercase();
    mime.starts_with("text/")
        || mime == "application/ttml+xml"
        || codecs.starts_with("stpp")
        || codecs.starts_with("wvtt")
}

/// Whether an adaptation set carries video or audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    /// Video (possibly with muxed audio).
    Video,
    /// Audio only.
    Audio,
}

/// An `AdaptationSet`.
#[derive(Debug, Clone, PartialEq)]
pub struct AdaptationSet {
    /// From `contentType`, else `mimeType` (set or first representation).
    pub kind: ContentKind,
    /// `mimeType` of the set.
    pub mime_type: Option<String>,
    /// `lang`.
    pub language: Option<String>,
    /// A `ContentProtection` element is present on the set.
    pub protected: bool,
    /// Representations, in document order.
    pub representations: Vec<Representation>,
}

/// A `Representation`, with inherited attributes already applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Representation {
    /// `id`.
    pub id: String,
    /// `bandwidth`, bits per second.
    pub bandwidth: u64,
    /// `width` (or the set's).
    pub width: Option<u32>,
    /// `height` (or the set's).
    pub height: Option<u32>,
    /// `codecs` (or the set's).
    pub codecs: Option<String>,
    /// `mimeType` (or the set's).
    pub mime_type: Option<String>,
    /// A `ContentProtection` element is present on the representation.
    pub protected: bool,
    pub(crate) base: Url,
    pub(crate) addressing: Addressing,
}

impl Representation {
    /// Number of media segments, computed without expanding them. A
    /// representation addressed by a single file counts as one.
    pub fn segment_count(&self) -> u64 {
        match &self.addressing {
            Addressing::Template { schedule, .. } => match schedule {
                Schedule::Fixed { count, .. } => *count,
                Schedule::Timeline(runs) => runs.iter().map(|r| r.count).sum(),
            },
            Addressing::List { segments, .. } => segments.len() as u64,
            Addressing::Base => 1,
        }
    }

    /// Builds the concrete initialization and media segment resources.
    pub(crate) fn expand(
        &self,
        limits: &Limits,
    ) -> Result<(Option<Resource>, Vec<Resource>), MediaError> {
        match &self.addressing {
            Addressing::Base => Ok((None, vec![Resource::whole(self.base.clone())])),
            Addressing::List { init, segments } => Ok((init.clone(), segments.clone())),
            Addressing::Template { .. } => {
                let window = self.template_window(limits)?;
                let segments = window.segments.into_iter().map(|s| s.resource).collect();
                Ok((window.init, segments))
            }
        }
    }

    /// The representation is addressed by a `SegmentTemplate`, so every
    /// segment has a number and a start time (what live tracking needs).
    pub(crate) fn is_template(&self) -> bool {
        matches!(self.addressing, Addressing::Template { .. })
    }

    /// The representation names an initialization section.
    pub(crate) fn has_init(&self) -> bool {
        match &self.addressing {
            Addressing::Template { init, .. } => init.is_some(),
            Addressing::List { init, .. } => init.is_some(),
            Addressing::Base => false,
        }
    }

    /// The segments of a `SegmentTemplate` representation with their
    /// numbers and times. For a live MPD read by [`parse_mpd_live`] these
    /// are the segments available now; for a static one, all of them.
    /// Refused for `SegmentList` and `SegmentBase` addressing, whose
    /// segments have no time a live capture could follow.
    pub fn segment_window(&self, limits: &Limits) -> Result<SegmentWindow, MediaError> {
        self.template_window(limits)
    }

    fn template_window(&self, limits: &Limits) -> Result<SegmentWindow, MediaError> {
        let Addressing::Template {
            media,
            init,
            start_number,
            first_index,
            timescale,
            pto,
            period_ns,
            schedule,
        } = &self.addressing
        else {
            return Err(unsupported("live DASH without SegmentTemplate addressing"));
        };
        let ctx = RenderCtx { rep: self, limits };
        let init = init
            .as_ref()
            .map(|t| ctx.resource(t, None, None))
            .transpose()?;
        let count = self.segment_count();
        if count > limits.max_segments_per_track {
            return Err(too_many_segments(limits));
        }
        let capacity = usize::try_from(count).map_err(|_| too_many_segments(limits))?;
        let mut out = Vec::with_capacity(capacity);
        let overflow = || malformed("segment number or time overflows");
        let mut push = |number: u64, time: u64, duration: u64| -> Result<(), MediaError> {
            out.push(WindowSegment {
                number,
                time,
                duration,
                resource: ctx.resource(media, Some(number), Some(time))?,
            });
            Ok(())
        };
        match schedule {
            Schedule::Fixed { duration, count } => {
                for i in 0..*count {
                    let index = first_index.checked_add(i).ok_or_else(overflow)?;
                    let number = start_number.checked_add(index).ok_or_else(overflow)?;
                    let time = index
                        .checked_mul(*duration)
                        .and_then(|t| t.checked_add(*pto))
                        .ok_or_else(overflow)?;
                    push(number, time, *duration)?;
                }
            }
            Schedule::Timeline(runs) => {
                let mut index: u64 = *first_index;
                for run in runs {
                    for k in 0..run.count {
                        let number = start_number.checked_add(index).ok_or_else(overflow)?;
                        let time = k
                            .checked_mul(run.duration)
                            .and_then(|t| t.checked_add(run.start))
                            .ok_or_else(overflow)?;
                        push(number, time, run.duration)?;
                        index += 1;
                    }
                }
            }
        }
        let end_time = period_ns.map(|ns| {
            let ticks = u128::from(ns) * u128::from(*timescale) / NS_PER_SEC;
            u64::try_from(u128::from(*pto) + ticks).unwrap_or(u64::MAX)
        });
        Ok(SegmentWindow {
            timescale: *timescale,
            init,
            segments: out,
            end_time,
        })
    }
}

/// A `SegmentTemplate` representation's segments with their identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentWindow {
    /// Ticks per second of `time` and `duration`.
    pub timescale: u64,
    /// The initialization section, if the template names one.
    pub init: Option<Resource>,
    /// Segments in presentation order.
    pub segments: Vec<WindowSegment>,
    /// Where the period ends, in the same ticks as `time` (presentation
    /// time offset included), when the MPD says how long it lasts.
    pub end_time: Option<u64>,
}

/// One segment of a [`SegmentWindow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSegment {
    /// `$Number$`.
    pub number: u64,
    /// `$Time$`: its start, in timescale ticks. This is what identifies a
    /// segment across live refreshes; numbers may be renumbered by a
    /// packager that slides its timeline without updating `startNumber`.
    pub time: u64,
    /// Its duration, in timescale ticks.
    pub duration: u64,
    /// Where to fetch it.
    pub resource: Resource,
}

struct RenderCtx<'a> {
    rep: &'a Representation,
    limits: &'a Limits,
}

impl RenderCtx<'_> {
    fn resource(
        &self,
        template: &Template,
        number: Option<u64>,
        time: Option<u64>,
    ) -> Result<Resource, MediaError> {
        let reference = template.render(self.rep, number, time, self.limits)?;
        Ok(Resource::whole(urls::resolve(
            &self.rep.base,
            &reference,
            self.limits,
        )?))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Addressing {
    Template {
        media: Template,
        init: Option<Template>,
        start_number: u64,
        /// Index of the first segment of `schedule` among all the
        /// template's segments: 0 for a static MPD; for a live window, how
        /// many segments lie before it (so `$Number$` stays the MPD's).
        first_index: u64,
        timescale: u64,
        pto: u64,
        /// The period's duration, when known.
        period_ns: Option<u64>,
        schedule: Schedule,
    },
    List {
        init: Option<Resource>,
        segments: Vec<Resource>,
    },
    /// The representation's BaseURL is the whole media file.
    Base,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Schedule {
    Fixed { duration: u64, count: u64 },
    Timeline(Vec<TimelineRun>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimelineRun {
    start: u64,
    duration: u64,
    count: u64,
}

fn too_many_segments(limits: &Limits) -> MediaError {
    too_large(format!(
        "more than {} segments in one representation",
        limits.max_segments_per_track
    ))
}

fn too_long(limits: &Limits) -> MediaError {
    too_large(format!(
        "presentation longer than {} seconds",
        limits.max_total_duration.as_secs()
    ))
}

/// Parses a static MPD fetched from `base_url`.
///
/// Refuses dynamic (live) MPDs, multiple periods, XLink and DOCTYPE. DRM
/// (`ContentProtection`) is recorded here and refused by the planner for the
/// representations it actually selects.
pub fn parse_mpd(base_url: &Url, xml: &str, limits: &Limits) -> Result<Mpd, MediaError> {
    let (root, total_ns) = read_static(base_url, xml, limits)?;
    let mut periods = root.children_named("Period");
    let period = periods
        .next()
        .ok_or_else(|| malformed("MPD has no Period"))?;
    if periods.next().is_some() {
        return Err(unsupported("multi-period MPD"));
    }
    let period_ns = match period.attr("duration") {
        Some(d) => Some(parse_duration_ns(d)?),
        None => {
            let start = period
                .attr("start")
                .map(parse_duration_ns)
                .transpose()?
                .unwrap_or(0);
            total_ns.map(|t| t.saturating_sub(start))
        }
    };
    check_duration(period_ns, limits)?;

    let mpd_base = level_base(base_url, &root, limits)?;
    let (sets, text_sets) = period_sets(&mpd_base, period, Timing::fixed(period_ns), limits)?;
    Ok(Mpd {
        media_presentation_duration: total_ns.map(Duration::from_nanos),
        adaptation_sets: sets,
        limits: limits.clone(),
        text_sets,
    })
}

/// The checks every static MPD passes before its periods are read: size,
/// URL, XML, root element, not dynamic, a bounded total duration.
fn read_static(base_url: &Url, xml: &str, limits: &Limits) -> Result<(Node, Option<u64>), MediaError> {
    let root = read_root(base_url, xml, limits)?;
    if is_dynamic(&root) {
        return Err(unsupported("live stream"));
    }
    let total_ns = root
        .attr("mediaPresentationDuration")
        .map(parse_duration_ns)
        .transpose()?;
    check_duration(total_ns, limits)?;
    Ok((root, total_ns))
}

/// Size, URL and XML checks, and an `MPD` root.
fn read_root(base_url: &Url, xml: &str, limits: &Limits) -> Result<Node, MediaError> {
    limits.check_manifest_size(xml.len())?;
    urls::check(base_url, limits)?;
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let root = xml::parse(xml, limits)?;
    if root.name != "MPD" {
        return Err(malformed("root element is not MPD"));
    }
    Ok(root)
}

fn is_dynamic(root: &Node) -> bool {
    root.attr("type").map(str::trim) == Some("dynamic")
}

/// How long a period lasts and, for a live MPD, where the wall clock is.
#[derive(Debug, Clone, Copy)]
struct Timing {
    period_ns: Option<u64>,
    live: Option<LiveClock>,
}

impl Timing {
    /// A static period: its length is all there is.
    fn fixed(period_ns: Option<u64>) -> Self {
        Timing {
            period_ns,
            live: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LiveClock {
    /// Now minus (`availabilityStartTime` + `Period@start`), in ns;
    /// negative before the period starts, `None` without
    /// `availabilityStartTime`.
    elapsed_ns: Option<i128>,
    /// `timeShiftBufferDepth`, in ns; `None` keeps everything since the start.
    tsbd_ns: Option<u64>,
}

/// One reading of a live (`type="dynamic"`) MPD at a given moment.
///
/// Every `SegmentTemplate` representation in [`LiveMpd::mpd`] holds only
/// the segments available at that moment: for `$Number$` with a duration,
/// those whose end has passed by the wall clock and lies within
/// `timeShiftBufferDepth`; for a `SegmentTimeline`, the listed ones within
/// that depth of the newest (an open `r="-1"` runs to now). Selection and
/// DRM refusal are the static planner's: see [`crate::plan::plan_dash_live`].
/// Reading an MPD again later gives the next window;
/// [`crate::live::DashLiveTracker`] turns successive windows into a capture.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveMpd {
    /// `type="dynamic"`. A live MPD whose refresh comes back static has
    /// ended: its windows hold the whole presentation.
    pub dynamic: bool,
    /// `availabilityStartTime`.
    pub availability_start_time: Option<SystemTime>,
    /// `minimumUpdatePeriod`: how often to read the MPD again.
    pub minimum_update_period: Option<Duration>,
    /// `timeShiftBufferDepth`: how far back segments stay available.
    pub time_shift_buffer_depth: Option<Duration>,
    /// `suggestedPresentationDelay`: how far behind the newest segment a
    /// player should start.
    pub suggested_presentation_delay: Option<Duration>,
    /// `Period@start`.
    pub period_start: Duration,
    /// How long the period lasts, when the MPD already says (a live stream
    /// that is ending).
    pub period_duration: Option<Duration>,
    /// The sets and representations with their current windows.
    pub mpd: Mpd,
}

impl LiveMpd {
    /// The representation with this `id` (unique within a period, ISO/IEC
    /// 23009-1 5.3.5.2), searching video, audio and then text sets, with
    /// whether it or its set carries `ContentProtection`.
    pub fn representation(&self, id: &str) -> Option<(&Representation, bool)> {
        let media = self.mpd.adaptation_sets.iter().find_map(|s| {
            s.representations
                .iter()
                .find(|r| r.id == id)
                .map(|r| (r, s.protected || r.protected))
        });
        media.or_else(|| {
            self.mpd
                .text_sets
                .iter()
                .find_map(|s| s.representations.iter().find(|r| r.id == id))
                .map(|r| (r, r.protected))
        })
    }
}

/// Reads a live MPD as it stands at `now` (see [`LiveMpd`]).
///
/// A static MPD is accepted too, as the last reading of a stream that has
/// ended, and reads exactly as [`parse_mpd`] reads it. Refused: several
/// periods in a live MPD (`Unsupported("multi-period live MPD")`), and
/// everything [`parse_mpd`] refuses. A `$Number$` template with a duration
/// needs `availabilityStartTime`; without it the MPD is malformed.
pub fn parse_mpd_live(
    base_url: &Url,
    xml: &str,
    now: SystemTime,
    limits: &Limits,
) -> Result<LiveMpd, MediaError> {
    let root = read_root(base_url, xml, limits)?;
    let duration = |name: &str| root.attr(name).map(parse_duration_ns).transpose();
    let minimum_update_period = duration("minimumUpdatePeriod")?.map(Duration::from_nanos);
    let tsbd_ns = duration("timeShiftBufferDepth")?;
    let suggested_presentation_delay =
        duration("suggestedPresentationDelay")?.map(Duration::from_nanos);
    let ast_ns = root
        .attr("availabilityStartTime")
        .map(parse_datetime_ns)
        .transpose()?;
    let availability_start_time = ast_ns.map(|ns| UNIX_EPOCH + Duration::from_nanos(ns));
    if !is_dynamic(&root) {
        let mpd = parse_mpd(base_url, xml, limits)?;
        return Ok(LiveMpd {
            dynamic: false,
            availability_start_time,
            minimum_update_period,
            time_shift_buffer_depth: tsbd_ns.map(Duration::from_nanos),
            suggested_presentation_delay,
            period_start: Duration::ZERO,
            period_duration: mpd.media_presentation_duration,
            mpd,
        });
    }
    let total_ns = duration("mediaPresentationDuration")?;
    check_duration(total_ns, limits)?;
    let mut periods = root.children_named("Period");
    let period = periods
        .next()
        .ok_or_else(|| malformed("MPD has no Period"))?;
    if periods.next().is_some() {
        return Err(unsupported("multi-period live MPD"));
    }
    let start_ns = period
        .attr("start")
        .map(parse_duration_ns)
        .transpose()?
        .unwrap_or(0);
    let period_ns = match period.attr("duration") {
        Some(d) => Some(parse_duration_ns(d)?),
        None => total_ns.map(|t| t.saturating_sub(start_ns)),
    };
    check_duration(period_ns, limits)?;
    let now_ns = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
    let elapsed_ns = ast_ns.map(|ast| now_ns - i128::from(ast) - i128::from(start_ns));
    let timing = Timing {
        period_ns,
        live: Some(LiveClock {
            elapsed_ns,
            tsbd_ns,
        }),
    };
    let mpd_base = level_base(base_url, &root, limits)?;
    let (sets, text_sets) = period_sets(&mpd_base, period, timing, limits)?;
    Ok(LiveMpd {
        dynamic: true,
        availability_start_time,
        minimum_update_period,
        time_shift_buffer_depth: tsbd_ns.map(Duration::from_nanos),
        suggested_presentation_delay,
        period_start: Duration::from_nanos(start_ns),
        period_duration: period_ns.map(Duration::from_nanos),
        mpd: Mpd {
            media_presentation_duration: total_ns.map(Duration::from_nanos),
            adaptation_sets: sets,
            limits: limits.clone(),
            text_sets,
        },
    })
}

/// The video and audio adaptation sets of one period.
fn period_sets(
    mpd_base: &Url,
    period: &Node,
    timing: Timing,
    limits: &Limits,
) -> Result<(Vec<AdaptationSet>, Vec<TextSet>), MediaError> {
    let period_base = level_base(mpd_base, period, limits)?;
    let mut video_reps = 0usize;
    let mut audio_reps = 0usize;
    let mut sets = Vec::new();
    let mut text_sets = Vec::new();
    for aset in period.children_named("AdaptationSet") {
        let Some(kind) = content_kind(aset) else {
            if text_sets.len() < limits.max_renditions && is_text_set(aset) {
                if let Some(text) = text_set(&period_base, period, aset, timing, limits) {
                    text_sets.push(text);
                }
            }
            continue;
        };
        let aset_base = level_base(&period_base, aset, limits)?;
        let mut representations = Vec::new();
        for rep in aset.children_named("Representation") {
            let (counter, cap) = match kind {
                ContentKind::Video => (&mut video_reps, limits.max_variants),
                ContentKind::Audio => (&mut audio_reps, limits.max_renditions),
            };
            *counter += 1;
            if *counter > cap {
                return Err(too_large(format!(
                    "more than {cap} representations of one kind"
                )));
            }
            let levels = Levels { period, aset, rep };
            representations.push(representation(&levels, &aset_base, timing, limits)?);
        }
        sets.push(AdaptationSet {
            kind,
            mime_type: aset.attr("mimeType").map(str::to_owned),
            language: aset.attr("lang").map(str::to_owned),
            protected: aset.child("ContentProtection").is_some(),
            representations,
        });
    }
    Ok((sets, text_sets))
}

/// A text set, or `None` when it is protected or nothing in it can be read.
fn text_set(
    period_base: &Url,
    period: &Node,
    aset: &Node,
    timing: Timing,
    limits: &Limits,
) -> Option<TextSet> {
    if aset.child("ContentProtection").is_some() {
        return None;
    }
    let aset_base = level_base(period_base, aset, limits).ok()?;
    let representations: Vec<Representation> = aset
        .children_named("Representation")
        .take(limits.max_renditions)
        .filter_map(|rep| {
            let levels = Levels { period, aset, rep };
            representation(&levels, &aset_base, timing, limits)
                .ok()
                .filter(|r| !r.protected)
        })
        .collect();
    if representations.is_empty() {
        return None;
    }
    let first = representations.first();
    Some(TextSet {
        language: aset.attr("lang").map(str::to_owned),
        mime_type: aset
            .attr("mimeType")
            .map(str::to_owned)
            .or_else(|| first.and_then(|r| r.mime_type.clone())),
        codecs: aset
            .attr("codecs")
            .map(str::to_owned)
            .or_else(|| first.and_then(|r| r.codecs.clone())),
        representations,
    })
}

/// Most periods accepted in one MPD. Real multi-period programmes (ad
/// breaks, chapters) have tens; each period costs a plan.
pub const MAX_PERIODS: usize = 512;

/// One period of a static MPD, ready to plan on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Period {
    /// `Period@id`, when present.
    pub id: Option<String>,
    /// When the period starts in the presentation.
    pub start: Duration,
    /// How long it lasts: `Period@duration`, else up to the next period's
    /// `start`, else (the last one) up to `mediaPresentationDuration`.
    pub duration: Option<Duration>,
    /// The period's video and audio sets, as [`parse_mpd`] would give them
    /// for a one-period MPD.
    pub mpd: Mpd,
}

/// Parses a static MPD with any number of periods (at most
/// [`MAX_PERIODS`]), in order. A one-period MPD gives one [`Period`] whose
/// sets are exactly [`parse_mpd`]'s. Dynamic MPDs are refused as by
/// [`parse_mpd`]; [`crate::plan::plan_dash_periods`] decides whether the
/// periods can be joined.
pub fn parse_mpd_periods(base_url: &Url, xml: &str, limits: &Limits) -> Result<Vec<Period>, MediaError> {
    let (root, total_ns) = read_static(base_url, xml, limits)?;
    let nodes: Vec<&Node> = root.children_named("Period").collect();
    if nodes.is_empty() {
        return Err(malformed("MPD has no Period"));
    }
    if nodes.len() > MAX_PERIODS {
        return Err(too_large(format!("more than {MAX_PERIODS} periods")));
    }
    let starts: Vec<Option<u64>> = nodes
        .iter()
        .map(|p| p.attr("start").map(parse_duration_ns).transpose())
        .collect::<Result<_, _>>()?;
    let mpd_base = level_base(base_url, &root, limits)?;
    let mut out = Vec::with_capacity(nodes.len());
    let mut cursor: u64 = 0;
    let mut total: u128 = 0;
    for (i, period) in nodes.iter().enumerate() {
        let start = starts[i].unwrap_or(cursor);
        if start < cursor {
            return Err(malformed("periods overlap or are out of order"));
        }
        let duration = match period.attr("duration") {
            Some(d) => Some(parse_duration_ns(d)?),
            None => match starts.get(i + 1).copied().flatten() {
                Some(next) => Some(
                    next.checked_sub(start)
                        .ok_or_else(|| malformed("periods overlap or are out of order"))?,
                ),
                None if i + 1 == nodes.len() => total_ns.map(|t| t.saturating_sub(start)),
                None => None,
            },
        };
        check_duration(duration, limits)?;
        total += u128::from(duration.unwrap_or(0));
        if total > limits.max_total_duration_ns() {
            return Err(too_long(limits));
        }
        let (sets, text_sets) = period_sets(&mpd_base, period, Timing::fixed(duration), limits)?;
        cursor = duration.map_or(start, |d| start.saturating_add(d));
        out.push(Period {
            id: period.attr("id").map(str::to_owned),
            start: Duration::from_nanos(start),
            duration: duration.map(Duration::from_nanos),
            mpd: Mpd {
                media_presentation_duration: duration.map(Duration::from_nanos),
                adaptation_sets: sets,
                limits: limits.clone(),
                text_sets,
            },
        });
    }
    Ok(out)
}

fn check_duration(ns: Option<u64>, limits: &Limits) -> Result<(), MediaError> {
    match ns {
        Some(ns) if u128::from(ns) > limits.max_total_duration_ns() => Err(too_long(limits)),
        _ => Ok(()),
    }
}

fn content_kind(aset: &Node) -> Option<ContentKind> {
    let from_mime = |m: &str| {
        if m.starts_with("video/") {
            Some(ContentKind::Video)
        } else if m.starts_with("audio/") {
            Some(ContentKind::Audio)
        } else {
            None
        }
    };
    match aset.attr("contentType") {
        Some("video") => Some(ContentKind::Video),
        Some("audio") => Some(ContentKind::Audio),
        Some(_) => None,
        None => aset
            .attr("mimeType")
            .or_else(|| {
                aset.child("Representation")
                    .and_then(|r| r.attr("mimeType"))
            })
            .and_then(from_mime),
    }
}

/// Applies an element's first `BaseURL` child, if any, to `parent`.
fn level_base(parent: &Url, node: &Node, limits: &Limits) -> Result<Url, MediaError> {
    match node
        .child("BaseURL")
        .map(|b| b.text.trim())
        .filter(|t| !t.is_empty())
    {
        Some(text) => urls::resolve(parent, text, limits),
        None => Ok(parent.clone()),
    }
}

/// The three levels at which segment information may appear, most specific
/// first when iterated.
struct Levels<'a> {
    period: &'a Node,
    aset: &'a Node,
    rep: &'a Node,
}

impl<'a> Levels<'a> {
    fn most_specific_first(&self) -> [&'a Node; 3] {
        [self.rep, self.aset, self.period]
    }

    fn inherited(&self, name: &str) -> Option<&'a str> {
        self.rep.attr(name).or_else(|| self.aset.attr(name))
    }
}

fn representation(
    levels: &Levels<'_>,
    aset_base: &Url,
    timing: Timing,
    limits: &Limits,
) -> Result<Representation, MediaError> {
    let rep = levels.rep;
    let id = rep
        .attr("id")
        .ok_or_else(|| malformed("Representation without id"))?;
    if id.len() > limits.max_url_len {
        return Err(too_large("Representation id is too long"));
    }
    let bandwidth = parse_u64(
        rep.attr("bandwidth")
            .ok_or_else(|| malformed("Representation without bandwidth"))?,
        "bandwidth",
    )?;
    let dimension = |name: &str| -> Result<Option<u32>, MediaError> {
        levels
            .inherited(name)
            .map(|v| {
                u32::try_from(parse_u64(v, name)?)
                    .map_err(|_| malformed(format!("{name} out of range")))
            })
            .transpose()
    };
    let base = level_base(aset_base, rep, limits)?;
    let addressing = addressing(levels, &base, timing, limits)?;
    Ok(Representation {
        id: id.to_owned(),
        bandwidth,
        width: dimension("width")?,
        height: dimension("height")?,
        codecs: levels.inherited("codecs").map(str::to_owned),
        mime_type: levels.inherited("mimeType").map(str::to_owned),
        protected: rep.child("ContentProtection").is_some(),
        base,
        addressing,
    })
}

/// Chooses the addressing scheme from the most specific level that declares
/// one. `SegmentTemplate` attributes are additionally inherited from the
/// less specific levels, as the standard allows.
fn addressing(
    levels: &Levels<'_>,
    base: &Url,
    timing: Timing,
    limits: &Limits,
) -> Result<Addressing, MediaError> {
    let order = levels.most_specific_first();
    for (i, level) in order.iter().enumerate() {
        if level.child("SegmentTemplate").is_some() {
            let templates: Vec<&Node> = order[i..]
                .iter()
                .filter_map(|l| l.child("SegmentTemplate"))
                .collect();
            return template_addressing(&templates, timing, limits);
        }
        if let Some(list) = level.child("SegmentList") {
            return list_addressing(list, base, limits);
        }
        if let Some(segment_base) = level.child("SegmentBase") {
            // The ranges only describe where the init data and index sit
            // inside the one file we download whole; validate and move on.
            if let Some(r) = segment_base.attr("indexRange") {
                parse_byte_range(r)?;
            }
            if let Some(r) = segment_base
                .child("Initialization")
                .and_then(|i| i.attr("range"))
            {
                parse_byte_range(r)?;
            }
            return Ok(Addressing::Base);
        }
    }
    Ok(Addressing::Base)
}

fn template_addressing(
    templates: &[&Node],
    timing: Timing,
    limits: &Limits,
) -> Result<Addressing, MediaError> {
    let period_ns = timing.period_ns;
    let attr = |name: &str| templates.iter().find_map(|t| t.attr(name));
    let media = attr("media").ok_or_else(|| malformed("SegmentTemplate without media"))?;
    let media = Template::parse(media, limits)?;
    if !media.varies() {
        return Err(malformed(
            "SegmentTemplate media has neither $Number$ nor $Time$",
        ));
    }
    let init = attr("initialization")
        .map(|t| Template::parse(t, limits))
        .transpose()?;
    if init.as_ref().is_some_and(Template::varies) {
        return Err(malformed(
            "SegmentTemplate initialization uses $Number$ or $Time$",
        ));
    }
    let timescale = attr("timescale")
        .map(|v| parse_u64(v, "timescale"))
        .transpose()?
        .unwrap_or(1);
    if timescale == 0 {
        return Err(malformed("timescale is zero"));
    }
    let start_number = attr("startNumber")
        .map(|v| parse_u64(v, "startNumber"))
        .transpose()?
        .unwrap_or(1);
    let pto = attr("presentationTimeOffset")
        .map(|v| parse_u64(v, "presentationTimeOffset"))
        .transpose()?
        .unwrap_or(0);

    let mut first_index = 0;
    let schedule = if let Some(timeline) = templates.iter().find_map(|t| t.child("SegmentTimeline"))
    {
        match timing.live {
            None => timeline_schedule(timeline, timescale, pto, period_ns, false, limits)?,
            Some(clock) => {
                // An open-ended `r="-1"` runs up to now (whole segments
                // only), or to the period's end once that has passed.
                let (open_ns, floor) = match (clock.elapsed_ns, period_ns) {
                    (Some(e), Some(p)) if e >= i128::from(p) => (Some(p), false),
                    (Some(e), _) => (Some(u64::try_from(e.max(0)).unwrap_or(u64::MAX)), true),
                    (None, p) => (p, false),
                };
                let schedule = timeline_schedule(timeline, timescale, pto, open_ns, floor, limits)?;
                let (schedule, skipped) = trim_timeline(schedule, timescale, clock.tsbd_ns);
                first_index = skipped;
                schedule
            }
        }
    } else if let Some(duration) = attr("duration") {
        let duration = parse_u64(duration, "duration")?;
        if duration == 0 {
            return Err(malformed("SegmentTemplate duration is zero"));
        }
        match timing.live {
            Some(clock) => {
                let (first, count) = live_number_window(clock, period_ns, timescale, duration, limits)?;
                first_index = first;
                Schedule::Fixed { duration, count }
            }
            None => {
                let period_ns = period_ns.ok_or_else(|| {
                    malformed("cannot count segments: neither Period@duration nor mediaPresentationDuration is set")
                })?;
                // count = ceil(period_seconds * timescale / duration), in integers.
                // Computed before anything is allocated: a one-tick duration over a
                // day is billions of segments and must fail here, not in expansion.
                let numerator = u128::from(period_ns) * u128::from(timescale);
                let denominator = u128::from(duration) * NS_PER_SEC;
                let count = numerator.div_ceil(denominator);
                if count > u128::from(limits.max_segments_per_track) {
                    return Err(too_many_segments(limits));
                }
                let count = u64::try_from(count).map_err(|_| too_many_segments(limits))?;
                Schedule::Fixed { duration, count }
            }
        }
    } else {
        return Err(malformed(
            "SegmentTemplate needs a duration or a SegmentTimeline",
        ));
    };
    Ok(Addressing::Template {
        media,
        init,
        start_number,
        first_index,
        timescale,
        pto,
        period_ns,
        schedule,
    })
}

/// The `$Number$` segments of a live `SegmentTemplate@duration` that are
/// available now, as `(index of the first, how many)`.
///
/// Segment `k` (from 0) covers `[k·d, (k+1)·d)` ticks of the period and is
/// available from when it has been fully produced (its end has passed)
/// until `timeShiftBufferDepth` after that (ISO/IEC 23009-1 5.3.9.5.3,
/// without `availabilityTimeOffset`: waiting for whole segments is always
/// safe). At the period's end the last, possibly shorter, segment is
/// complete. More than [`Limits::max_segments_per_track`] available
/// segments (no time-shift depth on a long-running stream) keeps the newest.
fn live_number_window(
    clock: LiveClock,
    period_ns: Option<u64>,
    timescale: u64,
    duration: u64,
    limits: &Limits,
) -> Result<(u64, u64), MediaError> {
    let elapsed = clock
        .elapsed_ns
        .ok_or_else(|| malformed("live MPD with SegmentTemplate@duration but no availabilityStartTime"))?;
    if elapsed <= 0 {
        return Ok((0, 0));
    }
    let elapsed = u128::try_from(elapsed).unwrap_or(u128::MAX);
    let ts = u128::from(timescale);
    let seg = u128::from(duration) * NS_PER_SEC;
    let available = match period_ns.map(u128::from) {
        Some(end) if elapsed >= end => (end * ts).div_ceil(seg),
        _ => elapsed.saturating_mul(ts) / seg,
    };
    let first = match clock.tsbd_ns.map(u128::from) {
        // The oldest segment whose end is no more than the depth ago.
        Some(depth) if elapsed > depth => (elapsed - depth).saturating_mul(ts).div_ceil(seg).saturating_sub(1),
        _ => 0,
    };
    let first = first.min(available);
    let first = first.max(available.saturating_sub(u128::from(limits.max_segments_per_track)));
    let overflow = || malformed("segment number overflows");
    Ok((
        u64::try_from(first).map_err(|_| overflow())?,
        u64::try_from(available - first).map_err(|_| overflow())?,
    ))
}

/// Drops the timeline's segments that ended more than
/// `timeShiftBufferDepth` before the newest listed one ended, and returns
/// how many were dropped. Measured from the timeline itself, not the local
/// clock, so a skewed clock cannot empty a window the server still offers.
fn trim_timeline(schedule: Schedule, timescale: u64, tsbd_ns: Option<u64>) -> (Schedule, u64) {
    let (Schedule::Timeline(runs), Some(depth)) = (&schedule, tsbd_ns) else {
        return (schedule, 0);
    };
    let Some(last) = runs.last() else {
        return (schedule, 0);
    };
    let end = |r: &TimelineRun| u128::from(r.start) + u128::from(r.count) * u128::from(r.duration);
    let depth_ticks = u128::from(depth) * u128::from(timescale) / NS_PER_SEC;
    let cutoff = end(last).saturating_sub(depth_ticks);
    let mut skipped: u64 = 0;
    let mut kept = Vec::with_capacity(runs.len());
    for run in runs {
        if end(run) < cutoff {
            skipped += run.count;
            continue;
        }
        // The first k whose end (start + (k+1)·d) reaches the cutoff.
        let drop = cutoff
            .saturating_sub(u128::from(run.start))
            .div_ceil(u128::from(run.duration))
            .saturating_sub(1);
        let drop = u64::try_from(drop).unwrap_or(u64::MAX).min(run.count);
        skipped += drop;
        if drop < run.count {
            kept.push(TimelineRun {
                start: run.start + drop * run.duration,
                duration: run.duration,
                count: run.count - drop,
            });
        }
    }
    (Schedule::Timeline(kept), skipped)
}

fn timeline_schedule(
    timeline: &Node,
    timescale: u64,
    pto: u64,
    period_ns: Option<u64>,
    floor_open_end: bool,
    limits: &Limits,
) -> Result<Schedule, MediaError> {
    let entries: Vec<&Node> = timeline.children_named("S").collect();
    let period_end: Option<u128> =
        period_ns.map(|ns| u128::from(pto) + u128::from(ns) * u128::from(timescale) / NS_PER_SEC);
    let max = u128::from(limits.max_segments_per_track);
    let mut runs = Vec::new();
    let mut cursor: u128 = 0;
    let mut first_start: Option<u128> = None;
    let mut total: u128 = 0;
    for (i, s) in entries.iter().enumerate() {
        if let Some(t) = s.attr("t") {
            let t = u128::from(parse_u64(t, "S@t")?);
            if t < cursor {
                return Err(malformed("SegmentTimeline entries overlap"));
            }
            cursor = t;
        }
        let d = parse_u64(s.attr("d").ok_or_else(|| malformed("S without d"))?, "S@d")?;
        if d == 0 {
            return Err(malformed("S@d is zero"));
        }
        let r = s.attr("r").map(parse_repeat).transpose()?.unwrap_or(0);
        let count: u128 = if r >= 0 {
            u128::from(r.unsigned_abs()) + 1
        } else {
            // r = -1: repeat until the next S@t, or the end of the period.
            let end = match entries.get(i + 1).and_then(|n| n.attr("t")) {
                Some(t) => u128::from(parse_u64(t, "S@t")?),
                None => period_end.ok_or_else(|| malformed("S@r=-1 with no known end time"))?,
            };
            let span = end.saturating_sub(cursor);
            if floor_open_end && entries.get(i + 1).is_none() {
                // A live timeline's last open run: whole segments only.
                span / u128::from(d)
            } else {
                span.div_ceil(u128::from(d))
            }
        };
        // Cap the running total before recording anything; `r` alone can
        // claim 2^63 repeats.
        total += count;
        if total > max {
            return Err(too_many_segments(limits));
        }
        if count == 0 {
            continue;
        }
        let start =
            u64::try_from(cursor).map_err(|_| malformed("SegmentTimeline time overflows"))?;
        first_start.get_or_insert(cursor);
        runs.push(TimelineRun {
            start,
            duration: d,
            count: u64::try_from(count).map_err(|_| too_many_segments(limits))?,
        });
        cursor = count
            .checked_mul(u128::from(d))
            .and_then(|span| cursor.checked_add(span))
            .ok_or_else(|| malformed("SegmentTimeline time overflows"))?;
    }
    if let Some(first) = first_start {
        let span_ns = (cursor - first)
            .checked_mul(NS_PER_SEC)
            .map(|v| v / u128::from(timescale))
            .ok_or_else(|| too_long(limits))?;
        if span_ns > limits.max_total_duration_ns() {
            return Err(too_long(limits));
        }
    }
    Ok(Schedule::Timeline(runs))
}

fn list_addressing(list: &Node, base: &Url, limits: &Limits) -> Result<Addressing, MediaError> {
    let resource = |url: Option<&str>, range: Option<&str>| -> Result<Resource, MediaError> {
        let url = match url {
            Some(u) => urls::resolve(base, u, limits)?,
            None => base.clone(),
        };
        let byte_range = range.map(parse_byte_range).transpose()?;
        Ok(Resource { url, byte_range })
    };
    let init = list
        .child("Initialization")
        .map(|i| resource(i.attr("sourceURL"), i.attr("range")))
        .transpose()?;
    let mut segments = Vec::new();
    for entry in list.children_named("SegmentURL") {
        if segments.len() as u64 >= limits.max_segments_per_track {
            return Err(too_many_segments(limits));
        }
        if let Some(r) = entry.attr("indexRange") {
            parse_byte_range(r)?;
        }
        segments.push(resource(entry.attr("media"), entry.attr("mediaRange"))?);
    }
    if let Some(duration) = list.attr("duration") {
        let duration = u128::from(parse_u64(duration, "duration")?);
        let timescale = u128::from(
            list.attr("timescale")
                .map(|v| parse_u64(v, "timescale"))
                .transpose()?
                .unwrap_or(1),
        );
        if timescale == 0 {
            return Err(malformed("timescale is zero"));
        }
        let span_ns = (segments.len() as u128 * duration).saturating_mul(NS_PER_SEC) / timescale;
        if span_ns > limits.max_total_duration_ns() {
            return Err(too_long(limits));
        }
    }
    Ok(Addressing::List { init, segments })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Literal(String),
    RepresentationId,
    Number(usize),
    Bandwidth(usize),
    Time(usize),
}

/// A validated `SegmentTemplate` media or initialization pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Template {
    parts: Vec<Part>,
}

/// `%0Nd` widths above this are refused; no real template pads beyond 10.
const MAX_WIDTH: usize = 32;

impl Template {
    pub(crate) fn parse(s: &str, limits: &Limits) -> Result<Self, MediaError> {
        if s.len() > limits.max_url_len {
            return Err(too_large("SegmentTemplate pattern is too long"));
        }
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut rest = s;
        while let Some(pos) = rest.find('$') {
            literal.push_str(&rest[..pos]);
            let after = &rest[pos + 1..];
            let end = after
                .find('$')
                .ok_or_else(|| malformed("unterminated $ in SegmentTemplate"))?;
            let ident = &after[..end];
            rest = &after[end + 1..];
            if ident.is_empty() {
                literal.push('$');
                continue;
            }
            let (name, format) = match ident.split_once('%') {
                Some((n, f)) => (n, Some(f)),
                None => (ident, None),
            };
            let width = format.map(parse_format).transpose()?;
            let part = match name {
                "RepresentationID" if width.is_none() => Part::RepresentationId,
                "RepresentationID" => {
                    return Err(malformed("$RepresentationID$ cannot carry a format tag"));
                }
                "Number" => Part::Number(width.unwrap_or(0)),
                "Bandwidth" => Part::Bandwidth(width.unwrap_or(0)),
                "Time" => Part::Time(width.unwrap_or(0)),
                other => {
                    return Err(unsupported(format!(
                        "SegmentTemplate identifier ${}$",
                        safe_token(other, "?")
                    )));
                }
            };
            if !literal.is_empty() {
                parts.push(Part::Literal(std::mem::take(&mut literal)));
            }
            parts.push(part);
        }
        literal.push_str(rest);
        if !literal.is_empty() {
            parts.push(Part::Literal(literal));
        }
        Ok(Template { parts })
    }

    /// True if the pattern changes from segment to segment.
    fn varies(&self) -> bool {
        self.parts
            .iter()
            .any(|p| matches!(p, Part::Number(_) | Part::Time(_)))
    }

    fn render(
        &self,
        rep: &Representation,
        number: Option<u64>,
        time: Option<u64>,
        limits: &Limits,
    ) -> Result<String, MediaError> {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Literal(s) => out.push_str(s),
                Part::RepresentationId => out.push_str(&rep.id),
                Part::Bandwidth(w) => out.push_str(&format!("{:0w$}", rep.bandwidth, w = *w)),
                Part::Number(w) => {
                    let n = number.ok_or_else(|| malformed("$Number$ is not allowed here"))?;
                    out.push_str(&format!("{n:0w$}", w = *w));
                }
                Part::Time(w) => {
                    let t = time.ok_or_else(|| malformed("$Time$ is not allowed here"))?;
                    out.push_str(&format!("{t:0w$}", w = *w));
                }
            }
            // Bound the work per render: a pattern repeating a long id must
            // fail as soon as it is too long, not after building megabytes.
            if out.len() > limits.max_url_len {
                return Err(MediaError::UnsafeUrl {
                    origin: redact_url(&rep.base),
                    reason: "URL too long",
                });
            }
        }
        Ok(out)
    }
}

fn parse_format(f: &str) -> Result<usize, MediaError> {
    let bad = || malformed("invalid format tag in SegmentTemplate");
    let digits = f
        .strip_prefix('0')
        .and_then(|d| d.strip_suffix('d'))
        .ok_or_else(bad)?;
    if digits.is_empty() || digits.len() > 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let width: usize = digits.parse().map_err(|_| bad())?;
    if width > MAX_WIDTH {
        return Err(bad());
    }
    Ok(width)
}

fn parse_u64(s: &str, what: &str) -> Result<u64, MediaError> {
    let s = s.trim();
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(malformed(format!("invalid integer in {what}")));
    }
    s.parse()
        .map_err(|_| malformed(format!("integer out of range in {what}")))
}

fn parse_repeat(s: &str) -> Result<i64, MediaError> {
    let s = s.trim();
    if s == "-1" {
        return Ok(-1);
    }
    let value = parse_u64(s, "S@r")?;
    i64::try_from(value).map_err(|_| malformed("S@r out of range"))
}

/// Parses `first-last` (inclusive).
fn parse_byte_range(s: &str) -> Result<(u64, u64), MediaError> {
    let (a, b) = s
        .trim()
        .split_once('-')
        .ok_or_else(|| malformed("invalid byte range"))?;
    let (a, b) = (parse_u64(a, "byte range")?, parse_u64(b, "byte range")?);
    if a > b {
        return Err(malformed("byte range ends before it starts"));
    }
    Ok((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(id: &str, bandwidth: u64) -> Representation {
        Representation {
            id: id.to_owned(),
            bandwidth,
            width: None,
            height: None,
            codecs: None,
            mime_type: None,
            protected: false,
            base: Url::parse("https://cdn.example.com/v/").expect("static URL"),
            addressing: Addressing::Base,
        }
    }

    #[test]
    fn template_substitution() {
        let l = Limits::default();
        let t = Template::parse(
            "$RepresentationID$/$Bandwidth$/seg-$Number%05d$-$Time$-$$.m4s",
            &l,
        )
        .expect("valid");
        assert_eq!(
            t.render(&rep("v1", 800_000), Some(42), Some(9000), &l),
            Ok("v1/800000/seg-00042-9000-$.m4s".to_owned())
        );
        let wide = Template::parse("$Number%010d$", &l).expect("valid");
        assert_eq!(
            wide.render(&rep("a", 1), Some(7), None, &l),
            Ok("0000000007".to_owned())
        );
        // Width is a minimum, not a truncation.
        let narrow = Template::parse("$Number%02d$", &l).expect("valid");
        assert_eq!(
            narrow.render(&rep("a", 1), Some(12345), None, &l),
            Ok("12345".to_owned())
        );
    }

    #[test]
    fn template_rejects_unknown_and_bad_identifiers() {
        let l = Limits::default();
        for (s, unsupported_expected) in [
            ("$SubNumber$", true),
            ("$Foo$.m4s", true),
            ("$number$", true),
            ("seg-$Number", false),
            ("$Number%5d$", false),
            ("$Number%05x$", false),
            ("$Number%099d$", false),
            ("$Number%0100d$", false),
            ("$RepresentationID%05d$", false),
        ] {
            let r = Template::parse(s, &l);
            if unsupported_expected {
                assert!(matches!(r, Err(MediaError::Unsupported(_))), "{s}: {r:?}");
            } else {
                assert!(matches!(r, Err(MediaError::Malformed(_))), "{s}: {r:?}");
            }
        }
    }

    #[test]
    fn render_stops_at_url_limit() {
        let l = Limits {
            max_url_len: 100,
            ..Limits::default()
        };
        let t = Template::parse(&"$RepresentationID$".repeat(5), &l).expect("valid");
        let r = t.render(&rep(&"x".repeat(30), 1), None, None, &l);
        assert!(
            matches!(
                r,
                Err(MediaError::UnsafeUrl {
                    reason: "URL too long",
                    ..
                })
            ),
            "{r:?}"
        );
    }

    #[test]
    fn byte_ranges_and_repeats() {
        assert_eq!(parse_byte_range("0-99"), Ok((0, 99)));
        assert!(parse_byte_range("99-0").is_err());
        assert!(parse_byte_range("5").is_err());
        assert!(parse_byte_range("-5").is_err());
        assert_eq!(parse_repeat("-1"), Ok(-1));
        assert_eq!(parse_repeat("3"), Ok(3));
        assert!(parse_repeat("-2").is_err());
        assert!(parse_repeat("18446744073709551615").is_err());
    }
}
