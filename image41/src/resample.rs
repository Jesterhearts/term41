//! Separable premultiplied-alpha RGBA image resampling.

const LANCZOS_RADIUS: f64 = 3.0;
// Cap cached horizontal weights (~1 MiB), premultiplied row scratch (~512 KiB),
// and batched streaming output (~1 MiB) so extreme reductions stay
// memory-bounded without losing weight reuse across rows.
const MAX_CACHED_HORIZONTAL_TAPS: usize = 131_072;
const MAX_PREMUL_ROW_LEN: usize = 16_384;
const STREAMING_BATCH_PIXELS: usize = 32_768;
const STREAMING_MAX_BATCH_ROWS: usize = 64;
const STREAMING_TILE_COLS: usize = 64;

/// Returns true when the displayed span shrinks the source on this axis.
pub fn needs_lanczos_downscale(
    source: usize,
    display: f32,
) -> bool {
    display.is_finite() && display > 0.0 && f64::from(display) < source as f64
}

/// How one axis maps output indices `0..count` onto source pixels
/// `0..source_len`.
#[derive(Debug, Clone, Copy)]
pub enum ResampleAxis {
    /// Copy source pixels directly from `start..start + count`.
    Direct { start: usize, count: usize },
    /// Linearly interpolate `count` output pixels starting at screen offset
    /// `first_offset` relative to the image origin.
    Linear {
        display: f64,
        first_offset: f64,
        count: usize,
    },
    /// Downscale with Lanczos3 onto `count` output pixels starting at screen
    /// offset `first_offset` relative to the image origin.
    Lanczos3 {
        display: f64,
        first_offset: f64,
        count: usize,
    },
}

impl ResampleAxis {
    pub fn count(self) -> usize {
        match self {
            Self::Direct { count, .. }
            | Self::Linear { count, .. }
            | Self::Lanczos3 { count, .. } => count,
        }
    }
}

/// Quantize a premultiplied `[r, g, b, a]` sample (in `0.0..=255.0`) to
/// premultiplied RGBA8 for GPU textures. Scales RGB proportionally when alpha
/// overshoots 255 and clamps RGB to `[0, alpha]` so Lanczos negative lobes
/// preserve straight color and never produce invalid premultiplied pixels.
pub fn premultiplied_rgba(sample: [f64; 4]) -> [u8; 4] {
    let [r, g, b, alpha] = clamp_premultiplied(sample);
    let alpha_u8 = alpha.round() as u8;
    if alpha_u8 == 0 {
        return [0; 4];
    }
    let quantize = |channel: f64| (channel.round() as u8).min(alpha_u8);
    [quantize(r), quantize(g), quantize(b), alpha_u8]
}

/// Quantize a premultiplied `[r, g, b, a]` sample (in `0.0..=255.0`) to
/// straight RGBA8 for software compositing.
pub fn straight_rgba(sample: [f64; 4]) -> [u8; 4] {
    let [r, g, b, alpha] = clamp_premultiplied(sample);
    let alpha_u8 = alpha.round() as u8;
    if alpha_u8 == 0 {
        return [0; 4];
    }
    let inv_alpha = 255.0 / alpha;
    let quantize = |channel: f64| (channel * inv_alpha).clamp(0.0, 255.0).round() as u8;
    [quantize(r), quantize(g), quantize(b), alpha_u8]
}

/// Separably resample straight-alpha RGBA source pixels in premultiplied float
/// space, emitting one premultiplied `[f64; 4]` row at a time in top-to-bottom
/// order. Returns the number of source pixels read.
///
/// `pixels` starts at the crop origin and `stride` is the number of pixels per
/// row in the full image.
pub fn resample_rows(
    pixels: &[[u8; 4]],
    stride: usize,
    [source_w, source_h]: [usize; 2],
    x_axis: ResampleAxis,
    y_axis: ResampleAxis,
    mut emit_row: impl FnMut(usize, &[[f64; 4]]),
) -> usize {
    let out_w = x_axis.count();
    let out_h = y_axis.count();
    if source_w == 0 || source_h == 0 || out_w == 0 || out_h == 0 {
        return 0;
    }
    debug_assert!(stride >= source_w);
    debug_assert!(pixels.len() >= (source_h - 1) * stride + source_w);

    match y_axis {
        ResampleAxis::Direct { start, count } => {
            resample_direct_y(pixels, stride, source_w, x_axis, start, count, emit_row)
        }
        ResampleAxis::Linear {
            display,
            first_offset,
            count,
        } => {
            let v_table = LinearTable::new(source_h, display, first_offset, count);
            resample_linear_y(pixels, stride, source_w, x_axis, &v_table, emit_row)
        }
        ResampleAxis::Lanczos3 {
            display,
            first_offset,
            count,
        } => {
            let v_plan = VerticalLanczos::new(source_h, display, first_offset, count);
            match x_axis {
                ResampleAxis::Direct { start, count } => {
                    let mut reads = 0;
                    stream_vertical_lanczos(
                        &v_plan,
                        count,
                        |src_y, dst| {
                            let row = &pixels[src_y * stride + start..][..count];
                            premultiply_slice(row, dst);
                            reads += count;
                        },
                        &mut emit_row,
                    );
                    reads
                }
                ResampleAxis::Linear {
                    display: x_display,
                    first_offset: x_offset,
                    count: x_count,
                } => {
                    // Filter Y first when X enlarges so tall narrow images only
                    // filter the needed source columns instead of all output
                    // columns.
                    let h_table = LinearTable::new(source_w, x_display, x_offset, x_count);
                    let src_x_start = h_table.min_src();
                    let src_x_len = h_table.max_src() - src_x_start;
                    let mut clamped = vec![[0.0; 4]; src_x_len];
                    let mut out_row = vec![[0.0; 4]; out_w];
                    let mut reads = 0;
                    stream_vertical_lanczos(
                        &v_plan,
                        src_x_len,
                        |src_y, dst| {
                            let row = &pixels[src_y * stride + src_x_start..][..src_x_len];
                            premultiply_slice(row, dst);
                            reads += src_x_len;
                        },
                        |row_idx, v_row| {
                            // Match the GPU path, which clamps premultiplied
                            // Lanczos texels before linear sampling along X.
                            for (dst, &sample) in clamped.iter_mut().zip(v_row) {
                                *dst = clamp_premultiplied(sample);
                            }
                            h_table.apply(&clamped, src_x_start, &mut out_row);
                            emit_row(row_idx, &out_row);
                        },
                    );
                    reads
                }
                ResampleAxis::Lanczos3 {
                    display: x_display,
                    first_offset: x_offset,
                    count: x_count,
                } => {
                    let mut h_filter =
                        HorizontalLanczos::new(source_w, x_display, x_offset, x_count);
                    let src_y_end = v_plan.src_y_end();
                    let mut reads = 0;
                    stream_vertical_lanczos(
                        &v_plan,
                        out_w,
                        |src_y, dst| {
                            reads += h_filter.apply_row(pixels, stride, src_y, src_y_end, dst);
                        },
                        &mut emit_row,
                    );
                    reads
                }
            }
        }
    }
}

fn resample_direct_y(
    pixels: &[[u8; 4]],
    stride: usize,
    source_w: usize,
    x_axis: ResampleAxis,
    start_y: usize,
    count_y: usize,
    mut emit_row: impl FnMut(usize, &[[f64; 4]]),
) -> usize {
    let out_w = x_axis.count();
    let mut out_row = vec![[0.0; 4]; out_w];
    let mut reads = 0;
    match x_axis {
        ResampleAxis::Direct { start, count } => {
            for (row_idx, src_y) in (start_y..start_y + count_y).enumerate() {
                let row = &pixels[src_y * stride + start..][..count];
                premultiply_slice(row, &mut out_row);
                reads += count;
                emit_row(row_idx, &out_row);
            }
        }
        ResampleAxis::Linear {
            display,
            first_offset,
            count,
        } => {
            let h_table = LinearTable::new(source_w, display, first_offset, count);
            let src_x_start = h_table.min_src();
            let src_x_len = h_table.max_src() - src_x_start;
            let mut premul_row = vec![[0.0; 4]; src_x_len];
            for (row_idx, src_y) in (start_y..start_y + count_y).enumerate() {
                let row = &pixels[src_y * stride + src_x_start..][..src_x_len];
                premultiply_slice(row, &mut premul_row);
                reads += src_x_len;
                h_table.apply(&premul_row, src_x_start, &mut out_row);
                emit_row(row_idx, &out_row);
            }
        }
        ResampleAxis::Lanczos3 {
            display,
            first_offset,
            count,
        } => {
            let mut h_filter = HorizontalLanczos::new(source_w, display, first_offset, count);
            let src_y_end = start_y + count_y;
            for (row_idx, src_y) in (start_y..src_y_end).enumerate() {
                reads += h_filter.apply_row(pixels, stride, src_y, src_y_end, &mut out_row);
                emit_row(row_idx, &out_row);
            }
        }
    }
    reads
}

enum HorizontalPass {
    Direct {
        start: usize,
        count: usize,
    },
    Linear {
        table: LinearTable,
        src_start: usize,
        premul: Vec<[f64; 4]>,
    },
    Lanczos3(HorizontalLanczos),
}

impl HorizontalPass {
    fn new(
        source_w: usize,
        x_axis: ResampleAxis,
    ) -> Self {
        match x_axis {
            ResampleAxis::Direct { start, count } => Self::Direct { start, count },
            ResampleAxis::Linear {
                display,
                first_offset,
                count,
            } => {
                let table = LinearTable::new(source_w, display, first_offset, count);
                let src_start = table.min_src();
                let src_len = table.max_src() - src_start;
                Self::Linear {
                    table,
                    src_start,
                    premul: vec![[0.0; 4]; src_len],
                }
            }
            ResampleAxis::Lanczos3 {
                display,
                first_offset,
                count,
            } => Self::Lanczos3(HorizontalLanczos::new(
                source_w,
                display,
                first_offset,
                count,
            )),
        }
    }

    fn apply_and_clamp_if_lanczos(
        &mut self,
        pixels: &[[u8; 4]],
        stride: usize,
        source_w: usize,
        src_y: usize,
        src_y_end: usize,
        dst: &mut [[f64; 4]],
    ) -> usize {
        match self {
            Self::Direct { start, count } => {
                let row = &pixels[src_y * stride..][..source_w];
                premultiply_slice(&row[*start..][..*count], dst);
                *count
            }
            Self::Linear {
                table,
                src_start,
                premul,
            } => {
                let row = &pixels[src_y * stride..][..source_w];
                premultiply_slice(&row[*src_start..][..premul.len()], premul);
                table.apply(premul, *src_start, dst);
                premul.len()
            }
            Self::Lanczos3(filter) => {
                let reads = filter.apply_row(pixels, stride, src_y, src_y_end, dst);
                // Match the GPU path, which clamps premultiplied Lanczos texels
                // before linear sampling along Y.
                for sample in dst.iter_mut() {
                    *sample = clamp_premultiplied(*sample);
                }
                reads
            }
        }
    }
}

fn resample_linear_y(
    pixels: &[[u8; 4]],
    stride: usize,
    source_w: usize,
    x_axis: ResampleAxis,
    v_table: &LinearTable,
    mut emit_row: impl FnMut(usize, &[[f64; 4]]),
) -> usize {
    let out_w = x_axis.count();
    let mut h_pass = HorizontalPass::new(source_w, x_axis);
    let src_y_end = v_table.max_src();
    // Adjacent source rows land in opposite slots so monotonic Y scans never
    // recompute a horizontally filtered row.
    type CachedRow = Option<(usize, Vec<[f64; 4]>)>;
    let mut cache: [CachedRow; 2] = [None, None];
    let mut out_row = vec![[0.0; 4]; out_w];
    let mut reads = 0;

    let mut ensure_row = |src_y: usize, cache: &mut [CachedRow; 2]| {
        let slot = &mut cache[src_y % 2];
        if slot.as_ref().is_some_and(|(cached, _)| *cached == src_y) {
            return;
        }
        let mut buf = slot
            .take()
            .map_or_else(|| vec![[0.0; 4]; out_w], |(_, buf)| buf);
        reads +=
            h_pass.apply_and_clamp_if_lanczos(pixels, stride, source_w, src_y, src_y_end, &mut buf);
        *slot = Some((src_y, buf));
    };

    for (row_idx, &tap) in v_table.taps.iter().enumerate() {
        if tap.w1 == 0.0 {
            ensure_row(tap.i0, &mut cache);
            let row = &cache[tap.i0 % 2].as_ref().unwrap().1;
            emit_row(row_idx, row);
        } else {
            let y0 = tap.i0;
            let y1 = tap.i0 + 1;
            ensure_row(y0, &mut cache);
            ensure_row(y1, &mut cache);
            let r0 = &cache[y0 % 2].as_ref().unwrap().1;
            let r1 = &cache[y1 % 2].as_ref().unwrap().1;
            let w0 = 1.0 - tap.w1;
            let w1 = tap.w1;
            for ((dst, &a), &b) in out_row.iter_mut().zip(r0).zip(r1) {
                dst[0] = a[0] * w0 + b[0] * w1;
                dst[1] = a[1] * w0 + b[1] * w1;
                dst[2] = a[2] * w0 + b[2] * w1;
                dst[3] = a[3] * w0 + b[3] * w1;
            }
            emit_row(row_idx, &out_row);
        }
    }
    reads
}

#[derive(Clone, Copy)]
struct VerticalTap {
    start: usize,
    end: usize,
    center: f64,
}

struct VerticalLanczos {
    source_len: usize,
    scale: f64,
    taps: Vec<VerticalTap>,
}

impl VerticalLanczos {
    fn new(
        source_len: usize,
        display: f64,
        first_offset: f64,
        count: usize,
    ) -> Self {
        let scale = source_len as f64 / display;
        let support = LANCZOS_RADIUS * scale;
        let max_index = (source_len - 1) as f64;
        let taps = (0..count)
            .map(|i| {
                let dst_offset = first_offset + i as f64 + 0.5;
                let center = dst_offset * scale - 0.5;
                let start = (center - support).floor().max(0.0) as usize;
                let end = (center + support).ceil().min(max_index) as usize + 1;
                VerticalTap { start, end, center }
            })
            .collect();
        Self {
            source_len,
            scale,
            taps,
        }
    }

    fn src_y_end(&self) -> usize {
        self.taps.last().map_or(0, |tap| tap.end)
    }

    fn max_overlap(&self) -> usize {
        let mut max_active = 1usize;
        let mut head = 0usize;
        for tail in 0..self.taps.len() {
            let tail_start = self.taps[tail].start;
            while head < tail && self.taps[head].end <= tail_start {
                head += 1;
            }
            max_active = max_active.max(tail - head + 1);
        }
        max_active
    }
}

/// Stream vertical Lanczos3 accumulation over source rows in a single pass.
/// Weights are evaluated once per `(src_y, out_y)` pair so vertical memory is
/// bounded by `~7 * row_width` regardless of the source height or downscale
/// ratio.
fn stream_vertical_lanczos(
    v_plan: &VerticalLanczos,
    row_width: usize,
    mut fill_src_row: impl FnMut(usize, &mut [[f64; 4]]),
    mut emit_row: impl FnMut(usize, &[[f64; 4]]),
) {
    let out_rows = v_plan.taps.len();
    if out_rows == 0 || row_width == 0 {
        return;
    }
    let src_y_start = v_plan.taps[0].start;
    let src_y_end = v_plan.src_y_end();
    let ring_slots = v_plan.max_overlap();
    let mut ring = vec![[0.0_f64; 4]; ring_slots * row_width];
    let mut weight_sums = vec![0.0_f64; ring_slots];
    let mut src_row = vec![[0.0_f64; 4]; row_width];
    let inv_scale = 1.0 / v_plan.scale;
    let max_src = (v_plan.source_len - 1) as f64;

    let mut next_emit = 0usize;
    let mut next_open = 0usize;

    for src_y in src_y_start..src_y_end {
        while next_open < out_rows && v_plan.taps[next_open].start <= src_y {
            let slot_idx = next_open % ring_slots;
            let slot = slot_idx * row_width;
            ring[slot..slot + row_width].fill([0.0; 4]);
            weight_sums[slot_idx] = 0.0;
            next_open += 1;
        }
        if next_emit == next_open {
            continue;
        }
        fill_src_row(src_y, &mut src_row);
        let src_y_f = src_y as f64;
        for (out_y, &tap) in v_plan
            .taps
            .iter()
            .enumerate()
            .take(next_open)
            .skip(next_emit)
        {
            let weight = lanczos3_weight((src_y_f - tap.center) * inv_scale);
            if weight == 0.0 {
                continue;
            }
            let slot_idx = out_y % ring_slots;
            weight_sums[slot_idx] += weight;
            let slot = slot_idx * row_width;
            let acc = &mut ring[slot..slot + row_width];
            for (dst, &src) in acc.iter_mut().zip(&src_row) {
                dst[0] += src[0] * weight;
                dst[1] += src[1] * weight;
                dst[2] += src[2] * weight;
                dst[3] += src[3] * weight;
            }
        }
        while next_emit < next_open && v_plan.taps[next_emit].end == src_y + 1 {
            let slot_idx = next_emit % ring_slots;
            let slot = slot_idx * row_width;
            let sum = weight_sums[slot_idx];
            if sum > 0.0 && sum.is_finite() {
                let inv_sum = 1.0 / sum;
                let finished = &mut ring[slot..slot + row_width];
                for pixel in finished.iter_mut() {
                    pixel[0] *= inv_sum;
                    pixel[1] *= inv_sum;
                    pixel[2] *= inv_sum;
                    pixel[3] *= inv_sum;
                }
                emit_row(next_emit, finished);
            } else {
                let fallback = v_plan.taps[next_emit].center.round().clamp(0.0, max_src) as usize;
                fill_src_row(fallback, &mut src_row);
                emit_row(next_emit, &src_row);
            }
            next_emit += 1;
        }
    }
    debug_assert_eq!(next_emit, out_rows);
}

#[derive(Clone, Copy)]
struct LinearTap {
    i0: usize,
    w1: f64,
}

struct LinearTable {
    taps: Vec<LinearTap>,
}

impl LinearTable {
    fn new(
        source_len: usize,
        display: f64,
        first_offset: f64,
        count: usize,
    ) -> Self {
        let scale = source_len as f64 / display;
        let max_index = (source_len - 1) as f64;
        let taps = (0..count)
            .map(|i| {
                let dst_offset = first_offset + i as f64 + 0.5;
                let center = (dst_offset * scale - 0.5).clamp(0.0, max_index);
                let i0 = center.floor() as usize;
                let t = center - i0 as f64;
                if t == 0.0 || i0 + 1 >= source_len {
                    LinearTap { i0, w1: 0.0 }
                } else {
                    LinearTap { i0, w1: t }
                }
            })
            .collect();
        Self { taps }
    }

    fn min_src(&self) -> usize {
        self.taps[0].i0
    }

    fn max_src(&self) -> usize {
        self.taps
            .iter()
            .map(|tap| tap.i0 + if tap.w1 == 0.0 { 1 } else { 2 })
            .max()
            .unwrap_or(0)
    }

    fn apply(
        &self,
        src: &[[f64; 4]],
        src_base: usize,
        dst: &mut [[f64; 4]],
    ) {
        for (out, &tap) in dst.iter_mut().zip(&self.taps) {
            let a = src[tap.i0 - src_base];
            if tap.w1 == 0.0 {
                *out = a;
            } else {
                let b = src[tap.i0 + 1 - src_base];
                let w0 = 1.0 - tap.w1;
                let w1 = tap.w1;
                *out = [
                    a[0] * w0 + b[0] * w1,
                    a[1] * w0 + b[1] * w1,
                    a[2] * w0 + b[2] * w1,
                    a[3] * w0 + b[3] * w1,
                ];
            }
        }
    }
}

#[derive(Clone, Copy)]
struct CachedTap {
    start: usize,
    offset: usize,
    len: usize,
}

#[derive(Clone, Copy)]
struct StreamingTap {
    start: usize,
    end: usize,
    center: f64,
}

struct StreamingHorizontal {
    source_len: usize,
    scale: f64,
    taps: Vec<StreamingTap>,
    batch_cap: usize,
    batch_start_y: usize,
    batch_len: usize,
    batch_out: Vec<[f64; 4]>,
    weight_sums: Vec<f64>,
    tile_offsets: Vec<usize>,
    tile_entries: Vec<(usize, f64)>,
}

impl StreamingHorizontal {
    fn new(
        source_len: usize,
        scale: f64,
        first_offset: f64,
        count: usize,
    ) -> Self {
        let support = LANCZOS_RADIUS * scale;
        let max_index = (source_len - 1) as f64;
        let taps = (0..count)
            .map(|i| {
                let dst_offset = first_offset + i as f64 + 0.5;
                let center = dst_offset * scale - 0.5;
                let start = (center - support).floor().max(0.0) as usize;
                let end = (center + support).ceil().min(max_index) as usize + 1;
                StreamingTap { start, end, center }
            })
            .collect();
        let batch_cap = (STREAMING_BATCH_PIXELS / count.max(1)).clamp(1, STREAMING_MAX_BATCH_ROWS);
        Self {
            source_len,
            scale,
            taps,
            batch_cap,
            batch_start_y: 0,
            batch_len: 0,
            batch_out: Vec::new(),
            weight_sums: vec![0.0; count],
            tile_offsets: Vec::with_capacity(STREAMING_TILE_COLS + 1),
            tile_entries: Vec::new(),
        }
    }

    fn refill_batch(
        &mut self,
        pixels: &[[u8; 4]],
        stride: usize,
        src_y: usize,
        src_y_end: usize,
    ) -> usize {
        let count = self.taps.len();
        let len = src_y_end.saturating_sub(src_y).clamp(1, self.batch_cap);
        let needed = len * count;
        if self.batch_out.len() < needed {
            self.batch_out.resize(needed, [0.0; 4]);
        }
        self.batch_out[..needed].fill([0.0; 4]);
        self.weight_sums.fill(0.0);

        let src_x_start = self.taps[0].start;
        let src_x_end = self.taps[count - 1].end;
        let inv_scale = 1.0 / self.scale;
        let max_index = (self.source_len - 1) as f64;
        let mut active_start = 0usize;
        let mut active_end = 0usize;

        for tile_start in (src_x_start..src_x_end).step_by(STREAMING_TILE_COLS) {
            let tile_end = (tile_start + STREAMING_TILE_COLS).min(src_x_end);
            self.tile_offsets.clear();
            self.tile_entries.clear();

            for src_x in tile_start..tile_end {
                self.tile_offsets.push(self.tile_entries.len());
                while active_end < count && self.taps[active_end].start <= src_x {
                    active_end += 1;
                }
                while active_start < active_end && self.taps[active_start].end <= src_x {
                    active_start += 1;
                }
                let src_x_f = src_x as f64;
                for (out_x, &tap) in self
                    .taps
                    .iter()
                    .enumerate()
                    .take(active_end)
                    .skip(active_start)
                {
                    let weight = lanczos3_weight((src_x_f - tap.center) * inv_scale);
                    if weight == 0.0 {
                        continue;
                    }
                    self.weight_sums[out_x] += weight;
                    self.tile_entries.push((out_x, weight));
                }
            }
            self.tile_offsets.push(self.tile_entries.len());
            if self.tile_entries.is_empty() {
                continue;
            }

            let tile_len = tile_end - tile_start;
            for r in 0..len {
                let src_row = &pixels[(src_y + r) * stride + tile_start..][..tile_len];
                let dst_row = &mut self.batch_out[r * count..][..count];
                for (col, &rgba) in src_row.iter().enumerate() {
                    let entries =
                        &self.tile_entries[self.tile_offsets[col]..self.tile_offsets[col + 1]];
                    if entries.is_empty() {
                        continue;
                    }
                    let px = premultiply_pixel(rgba);
                    for &(out_x, w) in entries {
                        let acc = &mut dst_row[out_x];
                        acc[0] += px[0] * w;
                        acc[1] += px[1] * w;
                        acc[2] += px[2] * w;
                        acc[3] += px[3] * w;
                    }
                }
            }
        }

        for (out_x, &sum) in self.weight_sums.iter().enumerate() {
            if sum > 0.0 && sum.is_finite() {
                let inv_sum = 1.0 / sum;
                for r in 0..len {
                    let acc = &mut self.batch_out[r * count + out_x];
                    acc[0] *= inv_sum;
                    acc[1] *= inv_sum;
                    acc[2] *= inv_sum;
                    acc[3] *= inv_sum;
                }
            } else {
                let fallback = self.taps[out_x].center.round().clamp(0.0, max_index) as usize;
                for r in 0..len {
                    self.batch_out[r * count + out_x] =
                        premultiply_pixel(pixels[(src_y + r) * stride + fallback]);
                }
            }
        }

        self.batch_start_y = src_y;
        self.batch_len = len;
        (src_x_end - src_x_start) * len
    }

    fn apply_row(
        &mut self,
        pixels: &[[u8; 4]],
        stride: usize,
        src_y: usize,
        src_y_end: usize,
        dst: &mut [[f64; 4]],
    ) -> usize {
        let count = self.taps.len();
        let reads = if src_y < self.batch_start_y || src_y >= self.batch_start_y + self.batch_len {
            self.refill_batch(pixels, stride, src_y, src_y_end)
        } else {
            0
        };
        let row_offset = (src_y - self.batch_start_y) * count;
        dst[..count].copy_from_slice(&self.batch_out[row_offset..row_offset + count]);
        reads
    }
}

enum HorizontalLanczos {
    Cached {
        taps: Vec<CachedTap>,
        weights: Vec<f64>,
        src_start: usize,
        premul: Vec<[f64; 4]>,
    },
    Streaming(Box<StreamingHorizontal>),
}

impl HorizontalLanczos {
    fn new(
        source_len: usize,
        display: f64,
        first_offset: f64,
        count: usize,
    ) -> Self {
        let scale = source_len as f64 / display;
        let support = LANCZOS_RADIUS * scale;
        let max_index = (source_len - 1) as f64;

        let mut src_start = source_len;
        let mut src_end = 0usize;
        let mut total_taps = 0usize;
        for i in 0..count {
            let dst_offset = first_offset + i as f64 + 0.5;
            let center = dst_offset * scale - 0.5;
            let first = (center - support).floor().max(0.0) as usize;
            let last = (center + support).ceil().min(max_index) as usize;
            src_start = src_start.min(first);
            src_end = src_end.max(last + 1);
            total_taps = total_taps.saturating_add(last - first + 1);
            if total_taps > MAX_CACHED_HORIZONTAL_TAPS
                || src_end.saturating_sub(src_start) > MAX_PREMUL_ROW_LEN
            {
                return Self::Streaming(Box::new(StreamingHorizontal::new(
                    source_len,
                    scale,
                    first_offset,
                    count,
                )));
            }
        }

        let inv_scale = 1.0 / scale;
        let max_tap_len = ((2.0 * support).ceil() as usize + 2).min(source_len);
        let mut taps = Vec::with_capacity(count);
        let mut weights = Vec::with_capacity(total_taps);
        let mut raw = Vec::with_capacity(max_tap_len);

        for i in 0..count {
            let dst_offset = first_offset + i as f64 + 0.5;
            let center = dst_offset * scale - 0.5;
            let first = (center - support).floor().max(0.0) as usize;
            let last = (center + support).ceil().min(max_index) as usize;
            let offset = weights.len();
            raw.clear();
            let mut sum = 0.0;
            for src in first..=last {
                let w = lanczos3_weight((src as f64 - center) * inv_scale);
                raw.push(w);
                sum += w;
            }
            if sum > 0.0 && sum.is_finite() {
                let inv_sum = 1.0 / sum;
                weights.extend(raw.iter().map(|&w| w * inv_sum));
                taps.push(CachedTap {
                    start: first,
                    offset,
                    len: raw.len(),
                });
            } else {
                let fallback = center.round().clamp(0.0, max_index) as usize;
                weights.push(1.0);
                taps.push(CachedTap {
                    start: fallback,
                    offset,
                    len: 1,
                });
            }
        }

        Self::Cached {
            taps,
            weights,
            src_start,
            premul: vec![[0.0; 4]; src_end.saturating_sub(src_start)],
        }
    }

    fn apply_row(
        &mut self,
        pixels: &[[u8; 4]],
        stride: usize,
        src_y: usize,
        src_y_end: usize,
        dst: &mut [[f64; 4]],
    ) -> usize {
        match self {
            Self::Cached {
                taps,
                weights,
                src_start,
                premul,
            } => {
                let row = &pixels[src_y * stride + *src_start..][..premul.len()];
                premultiply_slice(row, premul);
                for (out, &tap) in dst.iter_mut().zip(taps.iter()) {
                    let mut acc = [0.0_f64; 4];
                    let slice = &premul[tap.start - *src_start..][..tap.len];
                    let tap_weights = &weights[tap.offset..tap.offset + tap.len];
                    for (&pixel, &weight) in slice.iter().zip(tap_weights) {
                        acc[0] += pixel[0] * weight;
                        acc[1] += pixel[1] * weight;
                        acc[2] += pixel[2] * weight;
                        acc[3] += pixel[3] * weight;
                    }
                    *out = acc;
                }
                premul.len()
            }
            Self::Streaming(streaming) => {
                streaming.apply_row(pixels, stride, src_y, src_y_end, dst)
            }
        }
    }
}

fn lanczos3_weight(x: f64) -> f64 {
    let x = x.abs();
    if x < 1e-12 {
        1.0
    } else if x < LANCZOS_RADIUS {
        let pi_x = std::f64::consts::PI * x;
        let pi_x_over_3 = pi_x / LANCZOS_RADIUS;
        (pi_x.sin() / pi_x) * (pi_x_over_3.sin() / pi_x_over_3)
    } else {
        0.0
    }
}

fn premultiply_pixel([r, g, b, a]: [u8; 4]) -> [f64; 4] {
    let alpha = f64::from(a) * (1.0 / 255.0);
    [
        f64::from(r) * alpha,
        f64::from(g) * alpha,
        f64::from(b) * alpha,
        f64::from(a),
    ]
}

fn premultiply_slice(
    src: &[[u8; 4]],
    dst: &mut [[f64; 4]],
) {
    for (out, &rgba) in dst.iter_mut().zip(src) {
        *out = premultiply_pixel(rgba);
    }
}

fn clamp_premultiplied([r, g, b, a]: [f64; 4]) -> [f64; 4] {
    if a <= 0.0 || !a.is_finite() {
        return [0.0; 4];
    }
    // Scale premultiplied RGB proportionally when Lanczos overshoots alpha
    // past 255 so the underlying straight color does not brighten at edges.
    let (scale, alpha) = if a > 255.0 {
        (255.0 / a, 255.0)
    } else {
        (1.0, a)
    };
    [
        (r * scale).clamp(0.0, alpha),
        (g * scale).clamp(0.0, alpha),
        (b * scale).clamp(0.0, alpha),
        alpha,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lanczos3_preserves_constant_colors_and_premultiplied_alpha_bounds() {
        let color = [210, 90, 45, 128];
        let pixels = vec![color; 17 * 13];
        let mut premul = Vec::new();
        let mut straight = Vec::new();
        resample_rows(
            &pixels,
            17,
            [17, 13],
            ResampleAxis::Lanczos3 {
                display: 7.3,
                first_offset: -0.25,
                count: 7,
            },
            ResampleAxis::Lanczos3 {
                display: 5.7,
                first_offset: 0.125,
                count: 6,
            },
            |_, row| {
                for &sample in row {
                    premul.push(premultiplied_rgba(sample));
                    straight.push(straight_rgba(sample));
                }
            },
        );
        assert_eq!(premul.len(), 42);
        assert!(straight.iter().all(|&px| px == color));
        let scale = |c: u8, a: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        let expected_premul = [
            scale(color[0], color[3]),
            scale(color[1], color[3]),
            scale(color[2], color[3]),
            color[3],
        ];
        assert!(premul.iter().all(|&px| px == expected_premul));
    }

    #[test]
    fn lanczos3_preserves_constant_colors_across_wide_streaming_reductions() {
        // Extreme 1D spans must stream without large weight allocations or
        // floating-point drift on constant colors.
        assert!(matches!(
            HorizontalLanczos::new(16_777_216, 1.0, 0.0, 1),
            HorizontalLanczos::Streaming(_)
        ));

        let len = 262_144usize;
        let white = vec![[255, 255, 255, 255]; len];
        let mut h_out = [0; 4];
        resample_rows(
            &white,
            len,
            [len, 1],
            ResampleAxis::Lanczos3 {
                display: 1.0,
                first_offset: 0.0,
                count: 1,
            },
            ResampleAxis::Direct { start: 0, count: 1 },
            |_, row| h_out = premultiplied_rgba(row[0]),
        );
        assert_eq!(h_out, [255, 255, 255, 255]);

        let mut v_out = [0; 4];
        resample_rows(
            &white,
            1,
            [1, len],
            ResampleAxis::Direct { start: 0, count: 1 },
            ResampleAxis::Lanczos3 {
                display: 1.0,
                first_offset: 0.0,
                count: 1,
            },
            |_, row| v_out = premultiplied_rgba(row[0]),
        );
        assert_eq!(v_out, [255, 255, 255, 255]);
    }

    #[test]
    fn streaming_and_cached_horizontal_lanczos_match_on_multi_row_batches() {
        let (src_w, src_h) = (200usize, 10usize);
        let pixels: Vec<[u8; 4]> = (0..src_h)
            .flat_map(|y| {
                (0..src_w).map(move |x| {
                    [
                        ((x * 19 + y * 31) % 256) as u8,
                        ((x * 7 + y * 43) % 256) as u8,
                        ((x * 53 + y * 17) % 256) as u8,
                        (50 + ((x + y * 5) % 10) * 20) as u8,
                    ]
                })
            })
            .collect();
        let display = 37.3;
        let first_offset = -0.25;
        let count = 37usize;
        let mut cached = HorizontalLanczos::new(src_w, display, first_offset, count);
        assert!(matches!(cached, HorizontalLanczos::Cached { .. }));
        let mut streaming =
            StreamingHorizontal::new(src_w, src_w as f64 / display, first_offset, count);
        let mut cached_row = vec![[0.0; 4]; count];
        let mut stream_row = vec![[0.0; 4]; count];
        for src_y in 0..src_h {
            cached.apply_row(&pixels, src_w, src_y, src_h, &mut cached_row);
            streaming.apply_row(&pixels, src_w, src_y, src_h, &mut stream_row);
            for (a, b) in cached_row.iter().zip(&stream_row) {
                for c in 0..4 {
                    assert!(
                        (a[c] - b[c]).abs() < 1e-9,
                        "mismatch at row {src_y} channel {c}: {a:?} vs {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn mixed_axis_linear_pass_clamps_lanczos_overshoot_in_both_orientations() {
        // Shrinking an 8px white-to-black step to 7px rings above 255 on pixel
        // 2. Interpolating halfway toward a black neighbor must clamp before
        // the linear pass so software output matches GPU premultiplied
        // textures.
        let mut h_pixels = vec![[0, 0, 0, 255]; 8 * 2];
        h_pixels[0..4].fill([255, 255, 255, 255]);
        let mut h_rows = Vec::new();
        resample_rows(
            &h_pixels,
            8,
            [8, 2],
            ResampleAxis::Lanczos3 {
                display: 7.0,
                first_offset: 0.0,
                count: 7,
            },
            ResampleAxis::Linear {
                display: 4.0,
                first_offset: 0.0,
                count: 4,
            },
            |_, row| h_rows.push(row.iter().map(|&s| straight_rgba(s)[0]).collect::<Vec<_>>()),
        );
        // Row 1 has center 0.25 and row 2 has center 0.75; at index 2 (where
        // clamped white is 255, not ~280), row 1 is ~191 and row 2 is ~64.
        assert!(h_rows[1][2] <= 192, "overshoot leaked: {}", h_rows[1][2]);
        assert!(h_rows[2][2] <= 64, "overshoot leaked: {}", h_rows[2][2]);

        let mut v_pixels = vec![[0, 0, 0, 255]; 2 * 8];
        for y in 0..4 {
            v_pixels[y * 2] = [255, 255, 255, 255];
        }
        let mut v_rows = Vec::new();
        resample_rows(
            &v_pixels,
            2,
            [2, 8],
            ResampleAxis::Linear {
                display: 4.0,
                first_offset: 0.0,
                count: 4,
            },
            ResampleAxis::Lanczos3 {
                display: 7.0,
                first_offset: 0.0,
                count: 7,
            },
            |_, row| v_rows.push(row.iter().map(|&s| straight_rgba(s)[0]).collect::<Vec<_>>()),
        );
        assert!(v_rows[2][1] <= 192, "overshoot leaked: {}", v_rows[2][1]);
        assert!(v_rows[2][2] <= 64, "overshoot leaked: {}", v_rows[2][2]);
        for x in 0..7 {
            for y in 0..4 {
                assert!(
                    h_rows[y][x].abs_diff(v_rows[x][y]) <= 1,
                    "orientation mismatch at ({x}, {y}): {} vs {}",
                    h_rows[y][x],
                    v_rows[x][y],
                );
            }
        }
    }

    #[test]
    fn lanczos3_ringing_clamps_premultiplied_rgb_to_alpha_and_blocks_transparent_bleed() {
        // Sharp opaque-red step next to transparent green tests both negative
        // lobes (which can overshoot RGB > alpha) and transparent color bleed.
        let mut pixels = vec![[0, 255, 0, 0]; 16];
        pixels[4..12].fill([255, 0, 0, 255]);
        let mut out_premul = Vec::new();
        let mut out_straight = Vec::new();
        resample_rows(
            &pixels,
            16,
            [16, 1],
            ResampleAxis::Lanczos3 {
                display: 9.0,
                first_offset: 0.0,
                count: 9,
            },
            ResampleAxis::Direct { start: 0, count: 1 },
            |_, row| {
                for &sample in row {
                    out_premul.push(premultiplied_rgba(sample));
                    out_straight.push(straight_rgba(sample));
                }
            },
        );
        for [r, g, b, a] in out_premul {
            assert_eq!(g, 0, "transparent green must not bleed into output");
            assert_eq!(b, 0);
            assert!(r <= a, "premultiplied red {r} must not exceed alpha {a}");
        }
        for [r, g, b, a] in out_straight {
            assert_eq!(g, 0);
            assert_eq!(b, 0);
            if a > 0 {
                assert_eq!(r, 255);
            } else {
                assert_eq!(r, 0);
            }
        }
    }

    #[test]
    fn alpha_overshoot_preserves_straight_color_without_bright_fringe() {
        // Four opaque gray pixels followed by four transparent pixels shrunk
        // from 8 to 7 overshoots alpha above 255; straight color must stay 128.
        let mut pixels = vec![[0, 0, 0, 0]; 8];
        pixels[0..4].fill([128, 128, 128, 255]);
        let mut premul = Vec::new();
        let mut straight = Vec::new();
        resample_rows(
            &pixels,
            8,
            [8, 1],
            ResampleAxis::Lanczos3 {
                display: 7.0,
                first_offset: 0.0,
                count: 7,
            },
            ResampleAxis::Direct { start: 0, count: 1 },
            |_, row| {
                for &sample in row {
                    premul.push(premultiplied_rgba(sample));
                    straight.push(straight_rgba(sample));
                }
            },
        );
        for [r, g, b, a] in premul {
            assert_eq!((r, g, b), (r, r, r));
            if a == 255 {
                assert_eq!(r, 128);
            }
        }
        for [r, g, b, a] in straight {
            if a > 0 {
                assert_eq!([r, g, b], [128, 128, 128]);
            }
        }
    }

    #[test]
    fn mixed_scaling_reads_each_source_pixel_at_most_once_in_both_orientations() {
        let pixels = vec![[120, 80, 200, 255]; 4096 * 2];
        let reads_h = resample_rows(
            &pixels,
            4096,
            [4096, 2],
            ResampleAxis::Lanczos3 {
                display: 8.0,
                first_offset: 0.0,
                count: 8,
            },
            ResampleAxis::Linear {
                display: 512.0,
                first_offset: 0.0,
                count: 512,
            },
            |_, _| {},
        );
        assert_eq!(reads_h, 4096 * 2);

        let reads_v = resample_rows(
            &pixels,
            2,
            [2, 4096],
            ResampleAxis::Linear {
                display: 512.0,
                first_offset: 0.0,
                count: 512,
            },
            ResampleAxis::Lanczos3 {
                display: 8.0,
                first_offset: 0.0,
                count: 8,
            },
            |_, _| {},
        );
        assert_eq!(reads_v, 4096 * 2);
    }
}
