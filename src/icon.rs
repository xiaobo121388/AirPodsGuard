/// Generates a crisp anti-aliased RGBA AirPods icon at runtime for window & system tray.
pub fn render_airpods_icon_rgba(size: u32, status_dot: Option<(u8, u8, u8)>) -> Vec<u8> {
    let s = size as usize;
    let mut buf = vec![0u8; s * s * 4];

    let blend = |buf: &mut [u8], x: usize, y: usize, r: u8, g: u8, b: u8, a: u8| {
        if a == 0 {
            return;
        }
        let i = (y * s + x) * 4;
        let oa = buf[i + 3] as f32 / 255.0;
        let na = a as f32 / 255.0;
        let out_a = na + oa * (1.0 - na);
        if out_a <= 0.0 {
            return;
        }
        buf[i] = ((r as f32 * na + buf[i] as f32 * oa * (1.0 - na)) / out_a) as u8;
        buf[i + 1] = ((g as f32 * na + buf[i + 1] as f32 * oa * (1.0 - na)) / out_a) as u8;
        buf[i + 2] = ((b as f32 * na + buf[i + 2] as f32 * oa * (1.0 - na)) / out_a) as u8;
        buf[i + 3] = (out_a * 255.0) as u8;
    };

    let sdf_round_box = |px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, rad: f32| -> f32 {
        let qx = (px - cx).abs() - hw + rad;
        let qy = (py - cy).abs() - hh + rad;
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rad
    };

    let sf = size as f32;
    for y in 0..s {
        for x in 0..s {
            let u = (x as f32 + 0.5) / sf;
            let v = (y as f32 + 0.5) / sf;

            let d_bg = sdf_round_box(u, v, 0.5, 0.5, 0.46, 0.46, 0.22);
            let aa_bg = (0.5 - d_bg * sf).clamp(0.0, 1.0);
            if aa_bg > 0.0 {
                let br = (18.0 * (1.0 - v) + 11.0 * v) as u8;
                let bg = (38.0 * (1.0 - v) + 22.0 * v) as u8;
                let bb = (68.0 * (1.0 - v) + 42.0 * v) as u8;
                blend(&mut buf, x, y, br, bg, bb, (255.0 * aa_bg) as u8);
            }

            let d_lhead = sdf_round_box(u, v, 0.30, 0.35, 0.145, 0.13, 0.12);
            let d_lstem = sdf_round_box(u, v, 0.365, 0.60, 0.068, 0.22, 0.065);
            let d_left = d_lhead.min(d_lstem);

            let d_rhead = sdf_round_box(u, v, 0.70, 0.35, 0.145, 0.13, 0.12);
            let d_rstem = sdf_round_box(u, v, 0.635, 0.60, 0.068, 0.22, 0.065);
            let d_right = d_rhead.min(d_rstem);

            let d_pods = d_left.min(d_right);
            let aa_p = (0.5 - d_pods * sf).clamp(0.0, 1.0);
            if aa_p > 0.0 {
                let pr = (64.0 * (1.0 - v) + 10.0 * v) as u8;
                let pg = (186.0 * (1.0 - v) + 132.0 * v) as u8;
                blend(&mut buf, x, y, pr, pg, 255, (255.0 * aa_p) as u8);
            }

            let d_vl = sdf_round_box(u, v, 0.27, 0.35, 0.042, 0.022, 0.02);
            let d_vr = sdf_round_box(u, v, 0.73, 0.35, 0.042, 0.022, 0.02);
            let aa_v = (0.5 - d_vl.min(d_vr) * sf).clamp(0.0, 1.0);
            if aa_v > 0.0 {
                blend(&mut buf, x, y, 14, 28, 48, (235.0 * aa_v) as u8);
            }

            if let Some((dr, dg, db)) = status_dot {
                let d_ring = (u - 0.80).hypot(v - 0.80) - 0.17;
                let aa_ring = (0.5 - d_ring * sf).clamp(0.0, 1.0);
                if aa_ring > 0.0 {
                    blend(&mut buf, x, y, 12, 20, 32, (255.0 * aa_ring) as u8);
                }
                let d_dot = (u - 0.80).hypot(v - 0.80) - 0.12;
                let aa_dot = (0.5 - d_dot * sf).clamp(0.0, 1.0);
                if aa_dot > 0.0 {
                    blend(&mut buf, x, y, dr, dg, db, (255.0 * aa_dot) as u8);
                }
            }
        }
    }

    buf
}
