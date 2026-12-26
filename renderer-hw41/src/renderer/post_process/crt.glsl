// Built-in CRT post-processing shader for term41.
// Adapted from Jesterhearts/ratatui-wgpu (src/shaders/crt.wgsl), dedicated to the public domain.
// Shadow mask function originally from Timothy Lottes.

const vec3 MODULATE_CRT = vec3(1.0, 1.0, 1.0);
const float BRIGHTNESS = 0.09;
const float CURVE_FACTOR = 1.0;
const float GHOST_FACTOR = 0.15;
const float SCANLINE_FACTOR = 0.4;
const float CORNER_RADIUS = 210.0;
const float MASK_TYPE = 3.0;
const float MASK_STRENGTH = 0.2;

// From Timothy Lottes
vec3 crtMask(vec2 pos, float dark) {
    vec3 m = vec3(dark);

    if (MASK_TYPE == 1.0) {
        // TV
        float odd = float(fract(pos.x * (1.0 / 6.0)) < 0.5);
        float line = fract((pos.y + odd) * 0.5) < 0.5 ? dark : 1.0;

        float x = fract(pos.x * (1.0 / 3.0));
        if (x < 1.0 / 3.0) {
            m.r = 1.0;
        } else if (x < 2.0 / 3.0) {
            m.g = 1.0;
        } else {
            m.b = 1.0;
        }

        m *= line;
    } else if (MASK_TYPE == 2.0) {
        // Aperture-grille
        float x = fract(pos.x * (1.0 / 3.0));
        if (x < 1.0 / 3.0) {
            m.r = 1.0;
        } else if (x < 2.0 / 3.0) {
            m.g = 1.0;
        } else {
            m.b = 1.0;
        }
    } else if (MASK_TYPE == 3.0) {
        // Stretched VGA
        float x = fract(pos.x * (1.0 / 6.0));
        if (x < 1.0 / 3.0) {
            m.r = 1.0;
        } else if (x < 2.0 / 3.0) {
            m.g = 1.0;
        } else {
            m.b = 1.0;
        }
    } else if (MASK_TYPE == 4.0) {
        // VGA
        float x = fract(pos.x * (1.0 / 6.0));
        if (x < 1.0 / 3.0) {
            m.r = 1.0;
        } else if (x < 2.0 / 3.0) {
            m.g = 1.0;
        } else {
            m.b = 1.0;
        }
    }

    return m;
}

vec2 curveUv(vec2 uv) {
    vec2 curved = uv * 2.0 - 1.0;
    curved *= vec2(
        1.0 + curved.y * curved.y * 0.031,
        1.0 + curved.x * curved.x * 0.041
    );
    curved = curved * 0.5 + 0.5;
    return (curved - uv) * CURVE_FACTOR + uv;
}

float cornerDistance(vec2 uv) {
    vec2 inQuad = abs(uv * 2.0 - 1.0);
    vec2 extend = iResolution.xy * 0.5;
    vec2 coords = inQuad * (extend + CORNER_RADIUS);
    vec2 delta = max(coords - extend, vec2(0.0));
    return length(delta);
}

vec3 sampleGhostBlur(vec2 uv) {
    vec2 stepUv = 2.0 / iResolution.xy;
    vec3 sum = texture(iChannel0, uv).rgb * 0.4;
    sum += texture(iChannel0, uv + vec2(stepUv.x, 0.0)).rgb * 0.15;
    sum += texture(iChannel0, uv - vec2(stepUv.x, 0.0)).rgb * 0.15;
    sum += texture(iChannel0, uv + vec2(0.0, stepUv.y)).rgb * 0.15;
    sum += texture(iChannel0, uv - vec2(0.0, stepUv.y)).rgb * 0.15;
    return sum;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    vec2 curvedUv = mix(curveUv(uv), uv, 0.4);

    vec4 base = texture(iChannel0, curvedUv);
    vec3 col = base.rgb + BRIGHTNESS;

    // Ghosting offsets use +Y in Shadertoy bottom-left coordinates so the
    // ghost trails down and to the right, matching ratatui-wgpu.
    vec2 roff = vec2(curvedUv.x - 30.0 / iResolution.x, curvedUv.y + 15.0 / iResolution.y);
    vec3 red = sampleGhostBlur(roff) * vec3(0.5, 0.25, 0.25);

    vec2 goff = vec2(curvedUv.x - 35.0 / iResolution.x, curvedUv.y + 20.0 / iResolution.y);
    vec3 green = sampleGhostBlur(goff) * vec3(0.25, 0.5, 0.25);

    vec2 boff = vec2(curvedUv.x - 40.0 / iResolution.x, curvedUv.y + 25.0 / iResolution.y);
    vec3 blue = sampleGhostBlur(boff) * vec3(0.25, 0.25, 0.5);

    col += GHOST_FACTOR * red * 0.5 * (1.0 - col);
    col += GHOST_FACTOR * green * 0.5 * (1.0 - col);
    col += GHOST_FACTOR * blue * 0.5 * (1.0 - col);

    // Scanlines
    float scans = sin(curvedUv.y * iResolution.y * 2.0) * 0.25 + 0.75;
    vec3 colOrig = col;
    col *= scans;
    col = (col - colOrig) * SCANLINE_FACTOR + colOrig;

    // Shadow mask
    col *= crtMask(fragCoord, 1.0 - MASK_STRENGTH);

    // Rounded CRT bezel corners
    float dist = cornerDistance(curvedUv) - CORNER_RADIUS;
    dist = smoothstep(0.0, 100.0, dist);

    vec3 crtRgb = mix(col * MODULATE_CRT, vec3(0.0), dist);
    bool outside = curvedUv.x < 0.0 || curvedUv.x > 1.0 || curvedUv.y < 0.0 || curvedUv.y > 1.0;
    fragColor = outside ? vec4(0.0, 0.0, 0.0, 1.0) : vec4(crtRgb, 1.0);
}
