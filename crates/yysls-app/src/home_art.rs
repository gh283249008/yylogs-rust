//! The landscape is drawn once with each home frame. No textures or animation.
use anyhow::Result;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use yysls_overlay::d2d::rgba;
use yysls_overlay::LayeredSurface;

pub fn ink(color: u32) -> D2D1_COLOR_F {
    rgba((color >> 16) as u8, (color >> 8) as u8, color as u8, 1.0)
}

pub fn rect(x: f32, y: f32, width: f32, height: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    }
}

pub fn landscape(s: &LayeredSurface) -> Result<()> {
    let sky = s.linear_gradient_h(
        216.,
        944.,
        &[
            (0., ink(0x252733)),
            (0.44, ink(0x594043)),
            (0.68, ink(0xB0482F)),
            (0.84, ink(0xDE8654)),
            (1., ink(0xBC5939)),
        ],
    )?;
    unsafe {
        s.rt.FillRectangle(&rect(216., 86., 728., 202.), &sky);
    }
    let sun = ink(0xFFE2A2);
    for (radius, a) in [(65., 0.035), (53., 0.055), (41., 0.09)] {
        s.fill_ellipse(812., 151., radius, radius, rgba(255, 221, 146, a));
    }
    s.fill_ellipse(812., 151., 32., 32., sun);
    // A succession of ridges at different distances. Perturbing points
    // between the surveyed vertices keeps fine edges stable as DPI changes.
    let ridge = |points: &[(f32, f32)], tone, seed: u32, amplitude: f32| -> Result<()> {
        let mut shape = Vec::new();
        let mut random = seed;
        for pair in points.windows(2) {
            let (x, y) = pair[0];
            let (dx, dy) = (pair[1].0 - x, pair[1].1 - y);
            let count = (dx / 2.).ceil().max(1.) as i32;
            for index in 0..count {
                let t = index as f32 / count as f32;
                random = random.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = if index == 0 {
                    0.
                } else {
                    ((random >> 24) as f32 / 255. - 0.5) * amplitude
                };
                shape.push((x + dx * t, y + dy * t + noise));
            }
        }
        shape.push(*points.last().unwrap());
        shape.push((944., 288.));
        shape.push((points[0].0, 288.));
        s.fill_polygon(&shape, ink(tone))
    };
    ridge(
        &[
            (405., 247.),
            (532., 198.),
            (589., 170.),
            (608., 179.),
            (648., 156.),
            (667., 165.),
            (682., 168.),
            (714., 185.),
            (744., 163.),
            (751., 166.),
            (781., 151.),
            (801., 167.),
            (822., 165.),
            (842., 153.),
            (857., 158.),
            (899., 128.),
            (927., 153.),
            (944., 169.),
        ],
        0xE79967,
        119,
        4.,
    )?;
    ridge(
        &[
            (380., 262.),
            (557., 219.),
            (620., 185.),
            (636., 182.),
            (666., 152.),
            (690., 140.),
            (712., 154.),
            (716., 170.),
            (738., 182.),
            (759., 178.),
            (777., 189.),
            (804., 202.),
            (849., 181.),
            (875., 180.),
            (891., 160.),
            (899., 165.),
            (912., 149.),
            (944., 121.),
        ],
        0xA55541,
        23,
        6.,
    )?;
    ridge(
        &[
            (420., 260.),
            (565., 208.),
            (609., 224.),
            (640., 198.),
            (685., 177.),
            (709., 182.),
            (730., 205.),
            (770., 218.),
            (791., 223.),
            (836., 200.),
            (858., 201.),
            (866., 186.),
            (900., 174.),
            (935., 169.),
            (944., 155.),
        ],
        0x713E3C,
        47,
        5.,
    )?;
    // Mist over water and a broken reflection under the sun.
    let haze = s.linear_gradient_v(
        172.,
        277.,
        &[
            (0., rgba(255, 197, 115, 0.)),
            (0.64, rgba(255, 179, 110, 0.58)),
            (1., rgba(112, 65, 64, 0.30)),
        ],
    )?;
    unsafe {
        s.rt.FillRectangle(&rect(216., 172., 728., 116.), &haze);
    }
    for (x, y, w) in [
        (802., 228., 18.),
        (787., 231., 49.),
        (804., 235., 11.),
        (790., 239., 31.),
        (766., 243., 15.),
        (825., 247., 25.),
        (757., 253., 68.),
        (792., 260., 49.),
        (787., 266., 17.),
        (775., 271., 65.),
        (639., 190., 77.),
        (891., 178., 37.),
        (774., 145., 28.),
        (823., 143., 42.),
        (833., 139., 19.),
    ] {
        s.draw_line(x, y, x + w, y, rgba(255, 218, 147, 0.58), 0.85);
    }
    ridge(
        &[
            (500., 261.),
            (591., 211.),
            (610., 203.),
            (638., 175.),
            (656., 190.),
            (674., 192.),
            (695., 208.),
            (702., 220.),
            (719., 231.),
            (739., 234.),
            (752., 239.),
            (774., 244.),
            (779., 248.),
            (827., 265.),
            (944., 272.),
        ],
        0x44313A,
        51,
        4.,
    )?;
    ridge(
        &[
            (630., 281.),
            (753., 277.),
            (814., 262.),
            (847., 245.),
            (853., 234.),
            (874., 220.),
            (895., 219.),
            (905., 205.),
            (921., 201.),
            (944., 185.),
        ],
        0x282433,
        17,
        6.,
    )?;
    let dark = ink(0x211F2B);
    // Small watch pavilion above the right-hand cliff.
    s.draw_line(883., 173., 883., 199., dark, 1.6);
    for (y, w) in [(186., 13.), (196., 17.), (208., 20.)] {
        s.fill_polygon(
            &[
                (883. - w, y - 2.),
                (875., y - 2.5),
                (883., y - 8.),
                (891., y - 2.5),
                (883. + w, y - 2.),
                (893., y + 2.),
                (873., y + 2.),
            ],
            dark,
        )?;
        s.fill_rect(rect(875., y, 16., 10.), dark);
        for x in [878., 882., 886.] {
            s.fill_rect(rect(x, y + 3., 1.6, 3.8), rgba(246, 207, 138, 0.7));
        }
    }
    s.fill_rect(rect(869., 217., 28., 5.), dark);
    for (x, y, h) in [
        (915., 210., 32.),
        (926., 202., 21.),
        (857., 234., 16.),
        (939., 204., 41.),
        (693., 219., 22.),
        (682., 213., 16.),
        (671., 206., 23.),
        (735., 238., 12.),
    ] {
        s.draw_line(x, y + 3., x - 1.5, y - h, dark, 1.3);
        for i in 0..4 {
            let pct = i as f32 * 0.16;
            let w = (0.15 + pct * 0.22) * h;
            let at = y - h + pct * h;
            s.fill_polygon(
                &[
                    (x - 1.5, at),
                    (x + w * 0.42, at + 0.19 * h),
                    (x + w, at + 0.25 * h),
                    (x - 0.5, at + 0.22 * h),
                    (x - w, at + 0.28 * h),
                ],
                dark,
            )?;
        }
    }
    for (x, y, k) in [(728., 131., 1.), (743., 122., 0.65), (751., 134., 0.5)] {
        s.draw_line(x - 6. * k, y - 2. * k, x, y + 2. * k, dark, 1.5 * k);
        s.draw_line(x, y + 2. * k, x + 5. * k, y - 3. * k, dark, 1.5 * k);
    }
    let shade = s.linear_gradient_h(
        216.,
        710.,
        &[
            (0., ink(0x222833)),
            (0.35, ink(0x282934)),
            (0.68, rgba(46, 40, 49, 0.91)),
            (1., rgba(46, 40, 49, 0.)),
        ],
    )?;
    unsafe {
        s.rt.FillRectangle(&rect(216., 86., 494., 202.), &shade);
    }
    Ok(())
}

pub fn glyph(s: &LayeredSurface, index: usize, cx: f32, cy: f32, color: D2D1_COLOR_F) {
    let line = |x, y, u, v| s.draw_line(cx + x, cy + y, cx + u, cy + v, color, 1.55);
    match index {
        0 => {
            for x in [-8., 1.5] {
                for y in [-8., 1.5] {
                    s.stroke_rounded(rect(cx + x, cy + y, 6.5, 6.5), 1.6, color, 1.5);
                }
            }
        }
        1 => {
            s.stroke_rounded(rect(cx - 7., cy - 8., 14., 16.), 2., color, 1.55);
            for y in [-3.5, 0., 3.5] {
                line(-3.5, y, 3.5, y);
            }
        }
        2 => {
            line(-8., -7., -8., 7.);
            line(-8., 7., 8., 7.);
            for (x, y) in [(-3., 0.), (1., -5.), (5., -2.)] {
                line(x, y, x, 3.);
            }
        }
        3 => {
            for (y, k) in [(-5., 2.), (0., -3.), (5., 3.)] {
                line(-8., y, k - 2., y);
                line(k + 2., y, 8., y);
                s.stroke_ellipse(cx + k, cy + y, 2., 2., color, 1.4);
            }
        }
        4 => {
            line(-7., 3., -7., 7.);
            line(-7., 7., 7., 7.);
            line(7., 3., 7., 7.);
            line(0., 3., 0., -7.);
            line(-4., -3., 0., -7.);
            line(0., -7., 4., -3.);
        }
        _ => {
            s.stroke_ellipse(cx, cy - 3.5, 3.5, 3.5, color, 1.5);
            line(-7., 7., -5., 3.);
            line(5., 3., 7., 7.);
            line(-5., 3., 5., 3.);
        }
    }
}
