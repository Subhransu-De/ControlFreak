//! What the glow helper is told about an action that was sent, so it can draw a mark around the
//! place. A mark carries places on the screen only: never typed text, window names or keys.

use std::fmt;

/// An input action that was just sent. All places are signed virtual-desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A click. `half` is half the width and height of the clicked text, or zeros when only the
    /// point is known.
    Click {
        at: (i32, i32),
        half: (i32, i32),
        presses: u32,
    },
    /// The last click changed nothing in the window that was watched.
    Unchanged,
    /// A key press with no known place.
    Press,
    /// Typing on one line, from `left` to where the caret is now, with its foot at `foot`.
    Typed { left: i32, right: i32, foot: i32 },
    /// A scroll at a point. `way` is the direction the view moves over the page, -1 to 1.
    Scroll { at: (i32, i32), way: (i32, i32) },
    /// A finished drag.
    Drag { from: (i32, i32), to: (i32, i32) },
}

impl fmt::Display for Mark {
    /// The helper protocol's form, read back by `Mark::parse`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Click {
                at: (x, y),
                half: (width, height),
                presses,
            } => write!(formatter, "CLICK {x} {y} {width} {height} {presses}"),
            Self::Unchanged => formatter.write_str("UNCHANGED"),
            Self::Press => formatter.write_str("PRESS"),
            Self::Typed { left, right, foot } => {
                write!(formatter, "TYPED {left} {right} {foot}")
            }
            Self::Scroll {
                at: (x, y),
                way: (dx, dy),
            } => write!(formatter, "SCROLL {x} {y} {dx} {dy}"),
            Self::Drag {
                from: (x0, y0),
                to: (x1, y1),
            } => write!(formatter, "DRAG {x0} {y0} {x1} {y1}"),
        }
    }
}

impl Mark {
    /// Reads the fields written by [`Display`](fmt::Display). Lengths are kept to what a display
    /// can hold, so a wrong value can never ask for an unbounded drawing.
    pub(crate) fn parse(fields: &[&str]) -> Option<Self> {
        const MOST: i32 = 1 << 20;
        let (name, values) = fields.split_first()?;
        let values = values
            .iter()
            .map(|value| {
                value
                    .parse::<i32>()
                    .ok()
                    .filter(|value| (-MOST..=MOST).contains(value))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(match (*name, values.as_slice()) {
            ("CLICK", &[x, y, width, height, presses]) => Self::Click {
                at: (x, y),
                half: (width.clamp(0, 4_096), height.clamp(0, 4_096)),
                presses: u32::try_from(presses).ok()?.clamp(1, 3),
            },
            ("UNCHANGED", []) => Self::Unchanged,
            ("PRESS", []) => Self::Press,
            ("TYPED", &[left, right, foot]) => Self::Typed { left, right, foot },
            ("SCROLL", &[x, y, dx, dy]) => Self::Scroll {
                at: (x, y),
                way: (dx.signum(), dy.signum()),
            },
            ("DRAG", &[x0, y0, x1, y1]) => Self::Drag {
                from: (x0, y0),
                to: (x1, y1),
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_survive_the_trip_to_the_helper() {
        for mark in [
            Mark::Click {
                at: (-1200, 40),
                half: (60, 9),
                presses: 2,
            },
            Mark::Unchanged,
            Mark::Press,
            Mark::Typed {
                left: -90,
                right: 400,
                foot: 220,
            },
            Mark::Scroll {
                at: (5, 6),
                way: (0, -1),
            },
            Mark::Drag {
                from: (1, 2),
                to: (-3, 4),
            },
        ] {
            let line = mark.to_string();
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            assert_eq!(Mark::parse(&fields), Some(mark), "{line}");
        }
    }

    #[test]
    fn a_malformed_mark_is_refused() {
        for line in [
            "",
            "CLICK 1 2",
            "CLICK 1 2 3 4 5 6",
            "CLICK a 2 3 4 1",
            "TYPED 1 2 99999999999",
            "SCROLL 1 2 2000000 0",
            "WINK",
        ] {
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            assert_eq!(Mark::parse(&fields), None, "{line}");
        }
        assert_eq!(
            Mark::parse(&["CLICK", "0", "0", "9999", "9999", "9"]),
            Some(Mark::Click {
                at: (0, 0),
                half: (4_096, 4_096),
                presses: 3,
            }),
            "sizes are bounded"
        );
    }
}
