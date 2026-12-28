// Kimrashi - flat views drawn from a colour grid (see `GridState` in gpu.rs). Appended to the note
// shader's key positions and globals. Shades each pixel exactly as notes.wgsl shades the note in
// front there.

struct GridInfo {
    /// The viewport's top-left in framebuffer pixels.
    origin: vec2<f32>,
    /// The texture row at the keyboard line, how many rows from there on are painted, and the rows the
    /// texture holds: a strip (see strip.rs) wraps around in it.
    first: u32,
    painted: u32,
    ring: u32,
    /// Texture rows per pixel: 1, unless a strip for another note speed stands in.
    scale: f32,
    /// Pixels before the first row.
    lead: f32,
    /// The first row, from the row that `lit_from` and `lit_to` count from.
    lit_row: f32,
    /// The part of the view across the keys to draw.
    span: vec2<f32>,
    _pad2: vec2<f32>,
};
@group(0) @binding(2)
var<uniform> info: GridInfo;
/// Rows along time across, keys down: RGB the note's colour, alpha its row flags.
@group(0) @binding(3)
var cells: texture_2d<u32>;
/// Per pixel column across the keys: the natural (r) and sharp (g) there, 255 = none.
@group(0) @binding(4)
var columns: texture_2d<u32>;

@vertex
fn vs_grid(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    // Two triangles covering the keys that have notes, at the middle of this layer's depth range.
    let along = f32((0x32u >> i) & 1u) * 2.0 - 1.0;
    let across = mix(info.span.x, info.span.y, f32((0x2Cu >> i) & 1u)) * 2.0 - 1.0;
    let at = select(vec2<f32>(across, along), vec2<f32>(along, across), globals.horizontal != 0u);
    return vec4<f32>(at, globals.depth_base + globals.depth_scale * 0.5, 1.0);
}

@fragment
fn fs_grid(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let p = position.xy - info.origin;
    let horizontal = globals.horizontal != 0u;
    let time_px = select(globals.win_height, globals.win_width, horizontal);
    let key_px = select(globals.win_width, globals.win_height, horizontal);
    let rising = globals.direction_sign > 0.0;
    // Pixel centres along time from now, and along the keys from the lowest.
    var t: f32;
    var c: f32;
    if (horizontal) {
        t = select(p.x, time_px - p.x, rising);
        c = key_px - p.y;
    } else {
        t = select(time_px - p.y, p.y, rising);
        c = p.x;
    }
    if (t < info.lead) { discard; }
    let ahead = u32(max(floor((t - info.lead) * info.scale), 0.0));
    if (ahead >= info.painted) { discard; }
    let row = i32((info.first + ahead) % info.ring);
    let keys = textureLoad(columns, vec2<i32>(i32(floor(c)), 0), 0);
    var key = keys.g;
    var cell = vec4<u32>(0u);
    if (key != 255u) { cell = textureLoad(cells, vec2<i32>(row, i32(key)), 0); }
    if ((cell.a & 32u) == 0u) {
        key = keys.r;
        if (key == 255u) { discard; }
        cell = textureLoad(cells, vec2<i32>(row, i32(key)), 0);
        if ((cell.a & 32u) == 0u) { discard; }
    }
    let kp = key_positions[key];
    let width = (kp.right - kp.left) * key_px;
    let ux = (c - kp.left * key_px) / width;
    var starts = cell.a & 3u;
    // A strip's row doesn't know where the keyboard line is: a note that shows from its start (64) keeps
    // that border there while it sounds.
    if ((cell.a & 64u) != 0u) { starts = min(starts, ahead); }
    let from_start = f32(starts);
    let to_end = f32((cell.a >> 2u) & 3u);
    let thin = (cell.a & 16u) != 0u;
    let base = vec3<f32>(cell.rgb) / 255.0;
    var color = base;
    if (globals.flat_mode == 0u) {
        let srgb = base * base;
        let margin = 1.0 / max(width, 1.0);
        let border = ux < margin || ux > 1.0 - margin || from_start < 1.0 || to_end < 1.0;
        color = select(srgb, srgb * 0.4, border || thin);
    }
    if (globals.flat_mode == 2u) {
        let d = clamp(round(width * 0.075), 1.0, 3.0);
        let x = ux * width;
        let border = x < d || x > width - d || from_start < d || to_end < d;
        color = select(base * mix(1.0, 0.6, ux), base * 0.2, border || thin);
    }
    // Parallax, as in notes.wgsl: a note on the playhead is lit, and the past fades out toward the edge.
    if (globals.playhead > 0.0) {
        let lit_at = info.lit_row + f32(ahead);
        if (lit_at >= kp.lit_from && lit_at < kp.lit_to) { color = mix(color, vec3<f32>(1.0), 0.4); }
        color = color * mix(0.15, 1.0, min(t / time_px / globals.playhead, 1.0));
    }
    return vec4<f32>(color * globals.brightness, 1.0);
}
