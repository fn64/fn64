use super::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accent {
    #[default]
    Gold,
    Cobalt,
    Crimson,
    Emerald,
    Violet,
    Coral,
    Cyan,
    Silver,
}

impl Accent {
    pub const ALL: [Self; 8] = [
        Self::Gold,
        Self::Cobalt,
        Self::Crimson,
        Self::Emerald,
        Self::Violet,
        Self::Coral,
        Self::Cyan,
        Self::Silver,
    ];
    pub fn color(self) -> Color32 {
        rgb(match self {
            Self::Gold => 0xffcb71,
            Self::Cobalt => 0x699aff,
            Self::Crimson => 0xff536b,
            Self::Emerald => 0x48d9a5,
            Self::Violet => 0xb18aff,
            Self::Coral => 0xff906e,
            Self::Cyan => 0x53daee,
            Self::Silver => 0xc5cfdb,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltInAvatar {
    ControllerPort,
    Pad,
    Cartridge,
    Screen,
    Rumble,
    Memory,
    Fox,
    Cat,
    Frog,
    Owl,
    Shiba,
    Bear,
    Star,
    Orbit,
    #[serde(alias = "crown")]
    Trophy,
    Shield,
    #[serde(alias = "rocket")]
    Visor,
    #[serde(alias = "prism")]
    Mask,
    Moon,
    Flame,
    Bolt,
    #[serde(alias = "wave")]
    Ramen,
    #[serde(alias = "gem")]
    Vinyl,
    #[serde(alias = "spark")]
    Monogram,
}

impl BuiltInAvatar {
    pub const ALL: [Self; 24] = [
        Self::ControllerPort,
        Self::Pad,
        Self::Cartridge,
        Self::Screen,
        Self::Rumble,
        Self::Memory,
        Self::Fox,
        Self::Cat,
        Self::Frog,
        Self::Owl,
        Self::Shiba,
        Self::Bear,
        Self::Star,
        Self::Orbit,
        Self::Trophy,
        Self::Shield,
        Self::Visor,
        Self::Mask,
        Self::Moon,
        Self::Flame,
        Self::Bolt,
        Self::Ramen,
        Self::Vinyl,
        Self::Monogram,
    ];
    pub fn label(self) -> &'static str {
        [
            "Port Plug",
            "3-Prong Pad",
            "Gold Cart",
            "CRT Glow",
            "Rumble",
            "Memory Pak",
            "Pixel Fox",
            "Cozy Cat",
            "Astro Frog",
            "Night Owl",
            "Shiba",
            "Chill Bear",
            "Comet Star",
            "Warp Ring",
            "Trophy Cup",
            "Shield Crest",
            "Turbo Visor",
            "Phantom Mask",
            "Crescent Moon",
            "Ember Flame",
            "Neon Bolt",
            "Ramen Bowl",
            "Vinyl Disc",
            "Initials Monogram",
        ][self as usize]
    }
}

fn rgb(value: u32) -> Color32 {
    let [_, r, g, b] = value.to_be_bytes();
    Color32::from_rgb(r, g, b)
}

pub(super) fn paint(p: &Painter, rect: Rect, icon: BuiltInAvatar, accent: Accent, name: &str) {
    use BuiltInAvatar::*;
    let unit = rect.width() / 48.;
    let at = |x: i32, y: i32| rect.min + vec2(x as f32, y as f32) * unit;
    let circle = |x, y, r: i32, c| {
        p.circle_filled(at(x, y), r as f32 * unit, c);
    };
    let block = |x, y, w, h, c| {
        p.rect_filled(Rect::from_min_max(at(x, y), at(x + w, y + h)), 0, c);
    };
    let path = |points: &[(i32, i32)]| points.iter().map(|&(x, y)| at(x, y)).collect::<Vec<_>>();
    let line = |points: &[(i32, i32)], w: f32, c| {
        p.add(Shape::line(
            path(points),
            Stroke::new((w * unit).max(0.8), c),
        ));
    };
    let poly = |points: &[(i32, i32)], c| {
        p.add(Shape::convex_polygon(path(points), c, Stroke::NONE));
    };
    let ink = rgb(0x1b203b);
    let cream = rgb(0xfff1ce);
    let orange = rgb(0xff8539);
    let gold = rgb(0xffcb4d);
    let mint = rgb(0x69f1cf);
    let bg = if icon == Monogram {
        accent.color()
    } else {
        rgb([
            0xf2ba60, 0x8094d1, 0x93583c, 0x39868e, 0xb883e4, 0x709abe, 0x673624, 0xe99b99,
            0x355492, 0x8171bc, 0xffd685, 0x76c5bc, 0x5654ab, 0x343060, 0x27867b, 0x3a4e86,
            0xc64a55, 0x854e97, 0x39417b, 0x823547, 0x266fa7, 0xe38a61, 0xaf77aa,
        ][icon as usize])
    };
    circle(24, 24, 24, bg);
    match icon {
        ControllerPort => {
            block(22, 1, 4, 14, ink);
            poly(
                &[
                    (8, 20),
                    (14, 13),
                    (34, 13),
                    (40, 20),
                    (40, 32),
                    (34, 37),
                    (14, 37),
                    (8, 32),
                ],
                ink,
            );
            block(11, 21, 26, 10, cream);
            for x in [15, 24, 33] {
                circle(x, 26, 3, ink);
            }
        }
        Pad => {
            block(13, 13, 22, 14, cream);
            for (x, d) in [(13, -1), (24, 0), (35, 1)] {
                circle(x, 20, 8, cream);
                poly(
                    &[
                        (x - 7, 21),
                        (x + 7, 21),
                        (x + 4 * d + 2, 37),
                        (x + 4 * d - 2, 37),
                    ],
                    cream,
                );
            }
            block(9, 18, 9, 3, ink);
            block(12, 15, 3, 9, ink);
            circle(24, 25, 3, ink);
            circle(35, 17, 2, orange);
            circle(31, 22, 2, bg);
            circle(36, 23, 2, gold);
        }
        Cartridge => {
            poly(
                &[(8, 16), (17, 12), (31, 12), (40, 16), (40, 36), (8, 36)],
                gold,
            );
            block(14, 16, 20, 16, ink);
            circle(28, 21, 4, gold);
            poly(&[(15, 30), (22, 22), (31, 30)], orange);
            block(17, 35, 14, 2, cream);
        }
        Screen => {
            line(&[(17, 6), (24, 13), (31, 6)], 2.5, ink);
            block(8, 13, 32, 23, ink);
            block(11, 17, 21, 14, mint);
            for x in [16, 25] {
                block(x, 21, 2, 5, ink);
            }
            circle(36, 20, 2, gold);
            circle(36, 26, 2, orange);
        }
        Rumble => {
            block(15, 10, 18, 7, cream);
            block(12, 16, 24, 19, ink);
            poly(&[(23, 19), (29, 19), (20, 28), (18, 28)], gold);
            poly(&[(19, 25), (30, 25), (21, 33)], gold);
            for x in [7, 41] {
                line(&[(x, 16), (x + (x - 24) / 6, 23), (x, 31)], 2.5, cream);
            }
        }
        Memory => {
            poly(&[(11, 10), (30, 10), (37, 17), (37, 38), (11, 38)], cream);
            block(15, 10, 14, 10, ink);
            block(15, 25, 18, 13, ink);
            block(19, 28, 11, 2, mint);
            block(19, 33, 7, 2, mint);
        }
        Fox => {
            block(7, 14, 34, 17, orange);
            block(11, 27, 26, 9, cream);
            block(18, 34, 12, 6, cream);
            for x in [7, 33] {
                block(x, 8, 8, 11, orange);
                block(x + 1, 24, 5, 7, cream);
            }
            for x in [14, 30] {
                block(x, 20, 4, 5, ink);
            }
            block(21, 28, 6, 4, ink);
        }
        Cat | Shiba | Bear => {
            let coat = match icon {
                Cat => cream,
                Shiba => rgb(0xc9692a),
                _ => rgb(0x69372b),
            };
            for x in [11, 37] {
                if icon == Bear {
                    circle(x, 14, 7, ink);
                } else {
                    poly(&[(x, 7), (x - 3, 23), (24, 16)], coat);
                }
            }
            circle(24, 26, 16, coat);
            if icon == Bear {
                block(9, 19, 30, 5, ink);
                line(&[(13, 24), (18, 19)], 2., mint);
            }
            for x in [17, 31] {
                if icon == Cat {
                    line(&[(x - 3, 27), (x, 24), (x + 3, 27)], 2., ink);
                    block(x + 1, 15, 2, 5, orange);
                } else {
                    circle(x, 24, 3, ink);
                }
                if icon == Shiba {
                    block(x - 2, 19, 5, 2, cream);
                }
            }
            circle(24, 33, 8, cream);
            circle(24, 30, 3, ink);
            if icon == Shiba {
                block(22, 33, 4, 6, rgb(0xef8891));
            }
        }
        Frog => {
            circle(24, 24, 19, cream);
            circle(24, 24, 16, ink);
            circle(24, 28, 11, rgb(0x82da6a));
            for x in [16, 32] {
                circle(x, 20, 7, rgb(0x82da6a));
                circle(x, 20, 4, ink);
            }
            line(&[(19, 29), (23, 32), (26, 32), (30, 29)], 2., ink);
            circle(37, 7, 2, gold);
        }
        Owl => {
            circle(24, 26, 16, ink);
            for x in [8, 40] {
                poly(&[(x, 9), (x, 26), (24, 18)], ink);
            }
            for x in [16, 32] {
                circle(x, 23, 8, cream);
                circle(x, 23, 4, ink);
            }
            poly(&[(20, 30), (28, 30), (24, 35)], gold);
        }
        Star => {
            for y in [28, 36] {
                line(&[(y - 24, y + 6), (23, y - 7)], 4., orange);
            }
            circle(24, 24, 10, gold);
            for i in 0..5 {
                let a = std::f32::consts::TAU * i as f32 / 5.;
                let v = vec2(a.sin(), -a.cos()) * unit;
                let c = rect.center() + v * 7.;
                let side = vec2(-v.y, v.x) * 6.;
                p.add(Shape::convex_polygon(
                    vec![c - side, c + v * 11., c + side],
                    gold,
                    Stroke::NONE,
                ));
            }
            for x in [19, 29] {
                circle(x, 24, 2, ink);
            }
        }
        Orbit => {
            circle(24, 24, 13, rgb(0x9e76f1));
            circle(33, 7, 2, gold);
            line(
                &[
                    (10, 25),
                    (6, 31),
                    (8, 35),
                    (18, 33),
                    (36, 24),
                    (42, 18),
                    (39, 15),
                ],
                3.5,
                mint,
            );
        }
        Trophy => {
            line(
                &[
                    (14, 15),
                    (7, 15),
                    (10, 23),
                    (18, 26),
                    (30, 26),
                    (38, 22),
                    (40, 15),
                    (33, 15),
                ],
                3.,
                gold,
            );
            block(14, 10, 20, 10, gold);
            circle(24, 20, 10, gold);
            block(21, 26, 6, 10, gold);
            block(15, 35, 18, 4, gold);
            poly(&[(24, 13), (29, 19), (24, 24), (19, 19)], cream);
        }
        Shield => {
            poly(
                &[(24, 6), (41, 13), (37, 28), (24, 42), (11, 28), (7, 13)],
                gold,
            );
            poly(
                &[(24, 11), (36, 16), (33, 27), (24, 36), (15, 27), (12, 16)],
                ink,
            );
            line(&[(18, 23), (23, 28), (31, 18)], 3., mint);
        }
        Visor => {
            circle(24, 23, 16, cream);
            poly(&[(7, 23), (41, 23), (41, 34), (24, 39), (7, 34)], cream);
            poly(&[(9, 21), (39, 21), (34, 30), (17, 30)], ink);
            for x in [21, 28] {
                line(&[(x, 29), (x + 7, 22)], 2., mint);
            }
        }
        Mask => {
            poly(&[(7, 12), (24, 18), (24, 40), (11, 31)], cream);
            poly(&[(41, 12), (24, 18), (24, 40), (37, 31)], cream);
            for x in [12, 36] {
                poly(&[(x, 21), (x + (24 - x) / 4, 26), (24, 28)], ink);
            }
        }
        Moon => {
            circle(23, 24, 16, cream);
            circle(32, 17, 14, bg);
            for (w, h) in [(2, 7), (7, 2)] {
                poly(
                    &[(34 - w, 18), (34, 18 - h), (34 + w, 18), (34, 18 + h)],
                    gold,
                );
            }
        }
        Flame => {
            circle(24, 28, 14, orange);
            poly(&[(10, 28), (10, 18), (26, 29)], orange);
            poly(&[(14, 25), (24, 5), (37, 24)], orange);
            circle(24, 34, 7, gold);
            poly(&[(17, 33), (24, 20), (31, 33)], gold);
        }
        Bolt => {
            poly(&[(25, 6), (37, 6), (21, 27), (10, 27)], gold);
            poly(&[(25, 19), (39, 19), (14, 43)], gold);
        }
        Ramen => {
            for x in [28, 34] {
                line(&[(x - 8, 30), (x + 7, 8)], 2., ink);
            }
            circle(18, 23, 9, cream);
            circle(18, 23, 5, gold);
            circle(24, 23, 16, cream);
            block(8, 8, 32, 15, bg);
            circle(18, 23, 8, cream);
            circle(18, 23, 4, gold);
            block(7, 23, 34, 6, cream);
            block(8, 25, 32, 2, orange);
            for x in [29, 35] {
                line(&[(x - 4, 23), (x + 5, 10)], 2., ink);
            }
        }
        Vinyl => {
            circle(24, 24, 18, ink);
            circle(24, 24, 8, orange);
            circle(24, 24, 2, cream);
            line(&[(11, 22), (14, 16), (19, 13)], 2., cream);
            line(&[(29, 36), (34, 32), (37, 26)], 2., cream);
        }
        Monogram => {
            let initial = name
                .trim()
                .chars()
                .next()
                .and_then(|c| c.to_uppercase().next())
                .unwrap_or('?');
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                initial,
                display_font(26. * unit),
                ink,
            );
        }
    }
}
