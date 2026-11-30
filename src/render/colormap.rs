//! Sequential colormaps for segment values.
//!
//! Both maps are perceptually ordered (lightness increases monotonically) and
//! remain readable with the common forms of colour-vision deficiency, because
//! the order is carried by lightness rather than by a red/green hue contrast.
//! A single sequential map cannot reach 3:1 contrast against both a near-black
//! and a near-white canvas over its full range, so each map is windowed per
//! canvas family:
//!
//! - Depth / read count use viridis. Dark canvases use viridis 0.35–1.00
//!   (L* 43→91); light canvases use viridis 0.00–0.58 (L* 15→60).
//! - Length uses "amber", a warm map built with linear OKLab lightness
//!   (deep brown → copper → amber → sand). Dark canvases use 0.42–1.00
//!   (L* 49→93); light canvases use 0.00–0.56 (L* 18→59).
//!
//! WCAG 2.x contrast of the weakest end of each window against the canvases:
//!
//! | map / window     | Graphite | Midnight | Light | Paper |
//! |------------------|----------|----------|-------|-------|
//! | viridis, dark    | 3.15     | 3.35     |   –   |   –   |
//! | viridis, light   |   –      |   –      | 3.08  | 3.00  |
//! | amber, dark      | 3.87     | 4.12     |   –   |   –   |
//! | amber, light     |   –      |   –      | 3.17  | 3.09  |
//!
//! For reference, the previous rainbow map started at rgb(0,0,220), which has
//! 1.75:1 contrast on the Graphite canvas. Neither map contains magenta (the
//! selection colour) or grey (the missing-data colour). The tables below are
//! 33 samples of each window; intermediate values are interpolated linearly in
//! sRGB, which deviates from the source maps by less than one 8-bit step.

use egui::Color32;

type Lut = [[u8; 3]; 33];

const VIRIDIS_DARK: Lut = [
    [47, 108, 142],
    [45, 113, 142],
    [42, 118, 142],
    [41, 123, 142],
    [39, 128, 142],
    [37, 132, 142],
    [35, 137, 142],
    [33, 143, 141],
    [32, 147, 140],
    [31, 152, 139],
    [30, 157, 137],
    [31, 161, 135],
    [34, 167, 133],
    [37, 172, 130],
    [42, 176, 127],
    [49, 181, 123],
    [56, 185, 119],
    [66, 190, 113],
    [76, 194, 108],
    [86, 198, 103],
    [96, 202, 96],
    [108, 205, 90],
    [122, 209, 81],
    [134, 213, 73],
    [147, 215, 65],
    [160, 218, 57],
    [173, 220, 48],
    [189, 223, 38],
    [202, 225, 31],
    [216, 226, 25],
    [229, 228, 25],
    [241, 229, 29],
    [253, 231, 37],
];

const VIRIDIS_LIGHT: Lut = [
    [68, 1, 84],
    [70, 7, 90],
    [71, 14, 97],
    [72, 20, 103],
    [72, 27, 109],
    [72, 33, 115],
    [72, 38, 119],
    [71, 45, 123],
    [70, 51, 127],
    [69, 56, 130],
    [67, 62, 133],
    [65, 68, 135],
    [63, 72, 137],
    [61, 78, 138],
    [59, 82, 139],
    [56, 88, 140],
    [54, 93, 141],
    [52, 97, 141],
    [49, 102, 142],
    [47, 107, 142],
    [46, 111, 142],
    [44, 115, 142],
    [42, 120, 142],
    [40, 124, 142],
    [38, 129, 142],
    [37, 132, 142],
    [35, 137, 142],
    [33, 142, 141],
    [32, 146, 140],
    [31, 150, 139],
    [30, 155, 138],
    [31, 159, 136],
    [32, 163, 134],
];

const AMBER_DARK: Lut = [
    [175, 96, 3],
    [179, 99, 1],
    [182, 103, 7],
    [186, 107, 7],
    [191, 110, 1],
    [194, 114, 3],
    [198, 118, 7],
    [202, 122, 4],
    [206, 125, 2],
    [209, 129, 1],
    [212, 133, 12],
    [214, 138, 26],
    [216, 143, 37],
    [218, 148, 47],
    [220, 152, 56],
    [222, 157, 65],
    [224, 162, 73],
    [225, 167, 81],
    [226, 171, 90],
    [228, 176, 98],
    [229, 181, 106],
    [230, 186, 115],
    [231, 190, 124],
    [232, 195, 133],
    [233, 200, 142],
    [234, 204, 152],
    [237, 208, 156],
    [240, 213, 160],
    [243, 217, 163],
    [247, 221, 167],
    [250, 225, 170],
    [253, 229, 174],
    [255, 233, 183],
];

const AMBER_LIGHT: Lut = [
    [76, 30, 15],
    [83, 30, 11],
    [88, 31, 8],
    [94, 32, 5],
    [99, 33, 2],
    [103, 35, 0],
    [107, 38, 1],
    [110, 41, 2],
    [115, 44, 1],
    [119, 47, 0],
    [122, 50, 2],
    [126, 53, 2],
    [130, 56, 2],
    [133, 60, 3],
    [138, 62, 0],
    [141, 66, 2],
    [145, 69, 4],
    [149, 72, 2],
    [153, 75, 1],
    [157, 79, 0],
    [160, 82, 0],
    [164, 85, 1],
    [168, 89, 3],
    [171, 93, 5],
    [175, 96, 3],
    [179, 99, 1],
    [182, 103, 6],
    [186, 106, 6],
    [189, 110, 7],
    [194, 113, 2],
    [197, 117, 5],
    [201, 121, 1],
    [204, 124, 7],
];

fn sample(lut: &Lut, t: f32) -> Color32 {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let position = t * (lut.len() - 1) as f32;
    let index = (position as usize).min(lut.len() - 2);
    let fraction = position - index as f32;
    let [r0, g0, b0] = lut[index];
    let [r1, g1, b1] = lut[index + 1];
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * fraction).round() as u8;
    Color32::from_rgb(mix(r0, r1), mix(g0, g1), mix(b0, b1))
}

/// Relative luminance (WCAG 2.x) of an opaque colour.
pub(crate) fn relative_luminance(color: Color32) -> f32 {
    let channel = |value: u8| {
        let value = value as f32 / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

/// Light canvases (Light, Paper) use the darker colormap windows.
pub(crate) fn is_light_background(background: Color32) -> bool {
    relative_luminance(background) > 0.4
}

/// Depth and read-count colour for normalized position `t` on `background`.
pub fn depth_color_on(t: f32, background: Color32) -> Color32 {
    if is_light_background(background) {
        sample(&VIRIDIS_LIGHT, t)
    } else {
        sample(&VIRIDIS_DARK, t)
    }
}

/// Length colour for normalized position `t` on `background`.
pub fn length_color_on(t: f32, background: Color32) -> Color32 {
    if is_light_background(background) {
        sample(&AMBER_LIGHT, t)
    } else {
        sample(&AMBER_DARK, t)
    }
}

/// Uniform segment colour; at least 5.8:1 against every canvas preset.
pub(crate) fn uniform_color_on(background: Color32) -> Color32 {
    if is_light_background(background) {
        Color32::from_rgb(38, 99, 168)
    } else {
        Color32::from_rgb(96, 156, 226)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (a, b) = (relative_luminance(a), relative_luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn colormap_luminance_is_monotonic_and_contrasts_with_canvas() {
        let dark = [Color32::from_rgb(20, 22, 28), Color32::from_rgb(8, 14, 29)];
        let light = [
            Color32::from_rgb(250, 252, 255),
            Color32::from_rgb(252, 249, 241),
        ];
        for lut in [&VIRIDIS_DARK, &VIRIDIS_LIGHT, &AMBER_DARK, &AMBER_LIGHT] {
            let luminance: Vec<f32> = lut
                .iter()
                .map(|&[r, g, b]| relative_luminance(Color32::from_rgb(r, g, b)))
                .collect();
            assert!(luminance.windows(2).all(|pair| pair[1] > pair[0]));
        }
        for map in [depth_color_on, length_color_on] {
            for (background, family) in [(dark[0], dark), (light[0], light)] {
                let mut previous = -1.0;
                for step in 0..=256 {
                    let color = map(step as f32 / 256.0, background);
                    let luminance = relative_luminance(color);
                    // 8-bit rounding of interpolated channels may dip by
                    // less than one quantization step.
                    assert!(
                        luminance >= previous - 1e-3,
                        "luminance decreased at step {step}"
                    );
                    previous = luminance;
                    for canvas in family {
                        assert!(contrast(color, canvas) >= 2.95, "{color:?} on {canvas:?}");
                    }
                }
            }
        }
        for canvas in dark.into_iter().chain(light) {
            assert!(contrast(uniform_color_on(canvas), canvas) >= 4.5);
        }
    }

    #[test]
    fn colormap_handles_out_of_range_input() {
        let background = Color32::from_rgb(20, 22, 28);
        assert_eq!(
            depth_color_on(-1.0, background),
            depth_color_on(0.0, background)
        );
        assert_eq!(
            depth_color_on(2.0, background),
            depth_color_on(1.0, background)
        );
        assert_eq!(
            depth_color_on(f32::NAN, background),
            depth_color_on(0.0, background)
        );
    }
}
