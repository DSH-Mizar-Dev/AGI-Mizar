#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArcSegment {
    pub start: Point,
    pub end: Point,
    pub radius: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RingMark {
    pub center: Point,
    pub radius: f64,
    pub stroke_width: f64,
    pub arcs: [ArcSegment; 4],
    pub dot: Point,
    pub dot_radius: f64,
}

impl RingMark {
    pub const fn geometry() -> Self {
        Self {
            center: Point { x: 8.0, y: 8.0 },
            radius: 6.16,
            stroke_width: 1.376,
            arcs: [
                ArcSegment {
                    start: Point { x: 8.0, y: 1.84 },
                    end: Point { x: 12.2, y: 12.5 },
                    radius: 6.16,
                },
                ArcSegment {
                    start: Point { x: 10.11, y: 13.79 },
                    end: Point { x: 5.99, y: 13.82 },
                    radius: 6.16,
                },
                ArcSegment {
                    start: Point { x: 3.96, y: 12.65 },
                    end: Point { x: 2.11, y: 9.8 },
                    radius: 6.16,
                },
                ArcSegment {
                    start: Point { x: 1.87, y: 7.36 },
                    end: Point { x: 2.46, y: 5.3 },
                    radius: 6.16,
                },
            ],
            dot: Point { x: 4.04, y: 3.28 },
            dot_radius: 0.688,
        }
    }

    pub fn staggered_progress(elapsed_seconds: f64, duration_seconds: f64) -> [f64; 4] {
        let duration = duration_seconds.max(f64::EPSILON);
        std::array::from_fn(|index| {
            let phase = (elapsed_seconds - index as f64 * duration * 0.12) / duration;
            phase.clamp(0.0, 1.0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_uses_a_sixteen_point_canvas_four_clockwise_arcs_and_ten_o_clock_dot() {
        let ring = RingMark::geometry();
        assert_eq!(ring.center, Point { x: 8.0, y: 8.0 });
        assert_eq!(ring.radius, 6.16);
        assert_eq!(ring.arcs.len(), 4);
        assert_eq!(ring.arcs[0].start, Point { x: 8.0, y: 1.84 });
        assert_eq!(ring.arcs[0].end, Point { x: 12.2, y: 12.5 });
        assert_eq!(ring.arcs[1].start, Point { x: 10.11, y: 13.79 });
        assert_eq!(ring.arcs[2].end, Point { x: 2.11, y: 9.8 });
        assert_eq!(ring.stroke_width, 1.376);
        assert!(ring.dot.x < ring.center.x && ring.dot.y < ring.center.y);
        assert_eq!(ring.dot, Point { x: 4.04, y: 3.28 });
        assert_eq!(ring.dot_radius, 0.688);
        assert_eq!(RingMark::staggered_progress(0.0, 1.0), [0.0; 4]);
        assert_eq!(RingMark::staggered_progress(2.0, 1.0), [1.0; 4]);
    }
}
