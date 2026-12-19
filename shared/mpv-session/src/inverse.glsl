//!HOOK OUTPUT
//!BIND HOOKED
//!DESC Starsync SDR highlights
// libmpv has already converted the SDR picture to BT.2020/PQ. Expand
// only the top half of linear SDR, keeping RGB ratios intact.
vec4 hook() {
    vec4 pixel = HOOKED_tex(HOOKED_pos);
    const float m1 = 2610.0 / 16384.0;
    const float m2 = 2523.0 / 32.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = 2413.0 / 128.0;
    const float c3 = 2392.0 / 128.0;
    vec3 v = pow(clamp(pixel.rgb, 0.0, 1.0), vec3(1.0 / m2));
    vec3 nits = 10000.0 * pow(max(v - c1, 0.0) / (c2 - c3 * v), vec3(1.0 / m1));
    float peak = max(nits.r, max(nits.g, nits.b));
    float t = clamp(2.0 * peak / 203.0 - 1.0, 0.0, 1.0);
    if (t == 0.0) return pixel;
    nits *= 1.0 + (600.0 / 203.0 - 1.0) * t * t * t;
    v = pow(min(nits, 600.0) / 10000.0, vec3(m1));
    return vec4(pow((c1 + c2 * v) / (1.0 + c3 * v), vec3(m2)), pixel.a);
}
