//! The distance in metres between two shapes whose coordinates are degrees (CRS84): the shortest
//! geodesic between any two of their points (OGC 22-047r1, 10.9.15), on the WGS 84 ellipsoid.
//!
//! A side is straight in degrees, as the relations read it, and longitudes may go on past 180: a
//! shape is where it is after any whole turn. Two shapes that don't meet are nearest at a corner of
//! one of them, but for sides of many degrees, which the flattened globe bends towards each other
//! between their ends. So each corner, and each place ten degrees further along a side of more than
//! 30, is held against the other's sides. On a side the nearest place is first looked for in a plane
//! whose axes are scaled at the corner's latitude, and then moved along the side until the geodesic
//! to the corner stands square to it. On sides of many degrees a few millionths of the distance can
//! be lost, else nothing that a number shows.

use geo::{
    BoundingRect, Coord, CoordsIter, Distance, Geodesic, GeodesicBearing, Geometry,
    HaversineMeasure, Line, LinesIter, MapCoords, Point, Relate,
};

/// How many degrees a side is long, along or up.
fn degrees(side: Line<f64>) -> f64 {
    side.dx().abs().max(side.dy().abs())
}

/// Whether each coordinate is a place on the globe, within ten turns of it (so that a side's
/// pieces can be counted).
pub(super) fn on_globe(shape: &Geometry<f64>) -> bool {
    let within = |c: Coord<f64>| c.x.abs() <= 3_600.0 && c.y.abs() <= 90.0;
    shape.coords_iter().all(within)
}

pub(super) fn metres_between(a: &Geometry<f64>, b: &Geometry<f64>) -> Option<f64> {
    let points = matches!((a, b), (Geometry::Point(_), Geometry::Point(_)));
    if !points && a.relate(b).is_intersects() {
        return Some(0.0);
    }
    if !(on_globe(a) && on_globe(b)) {
        return None;
    }
    if let (Geometry::Point(a), Geometry::Point(b)) = (a, b) {
        return Some(Geodesic.distance(*a, *b));
    }
    // They also meet if they do so after a whole turn that brings their boxes together.
    let (a_box, b_box) = (a.bounding_rect()?, b.bounding_rect()?);
    let first = ((a_box.min().x - b_box.max().x) / 360.0).ceil() as i32;
    let last = ((a_box.max().x - b_box.min().x) / 360.0).floor() as i32;
    for by in (first..=last)
        .filter(|turn| *turn != 0)
        .map(|turn| 360.0 * f64::from(turn))
    {
        let there = b.map_coords(|c| geo::coord! { x: c.x + by, y: c.y });
        if a.relate(&there).is_intersects() {
            return Some(0.0);
        }
    }
    let mut least = f64::INFINITY;
    for (from, to) in [(a, b), (b, a)] {
        // Looking a little beyond the least tells how far the next places can be passed over: that
        // pays on a walk of many.
        let ahead = if from.coords_count() > 256 {
            1.125
        } else {
            1.0
        };
        // The place looked from last, and what the other shape is away from it at least.
        let mut last: Option<(Coord<f64>, f64)> = None;
        let mut hold = |at| {
            // From here it is nearer than that by no more than the way between the two.
            if last.is_some_and(|(there, away)| away - at_most(at - there) >= least) {
                return;
            }
            let away = nearest(at, to, least * ahead);
            least = least.min(away);
            last = Some((at, away));
        };
        from.coords_iter().for_each(&mut hold);
        each_side(from, &mut |side| {
            let long = degrees(side);
            let n = if long > 30.0 {
                (long / 10.0).ceil() as i32
            } else {
                1
            };
            (1..n).for_each(|i| hold(side.start + side.delta() * (f64::from(i) / f64::from(n))));
        });
    }
    least.is_finite().then_some(least)
}

/// The distance from this place to the shape, or `bound` where it is no less.
fn nearest(at: Coord<f64>, to: &Geometry<f64>, bound: f64) -> f64 {
    let mut corner = Corner::new(at, bound);
    if bound.is_infinite() {
        // The side that looks nearest goes first: most others then lie out of reach.
        let (scale, mut first) = (corner.scale, (f64::INFINITY, None));
        each_side(to, &mut |side| {
            let (_, square) = foot(side.start - at, side.end - at, scale);
            if square < first.0 {
                first = (square, Some(side));
            }
        });
        first.1.into_iter().for_each(|side| corner.side(side));
    }
    each_side(to, &mut |side| corner.side(side));
    corner.least
}

/// Every side of the shape; a point is a side without length.
fn each_side(shape: &Geometry<f64>, each: &mut dyn FnMut(Line<f64>)) {
    match shape {
        Geometry::Point(p) => each(Line::new(p.0, p.0)),
        Geometry::MultiPoint(m) => m.iter().for_each(|p| each(Line::new(p.0, p.0))),
        Geometry::Line(l) => each(*l),
        Geometry::LineString(l) => l.lines().for_each(each),
        Geometry::MultiLineString(m) => m.lines_iter().for_each(each),
        Geometry::Polygon(p) => p.lines_iter().for_each(each),
        Geometry::MultiPolygon(m) => m.lines_iter().for_each(each),
        Geometry::Rect(r) => r.lines_iter().for_each(each),
        Geometry::Triangle(t) => t.lines_iter().for_each(each),
        Geometry::GeometryCollection(c) => c.iter().for_each(|g| each_side(g, each)),
    }
}

const RADIUS: f64 = 6_378_137.0;
const ECCENTRICITY_SQUARED: f64 = 0.006_694_379_990_141_317;

/// Nowhere is the globe bent more than this sphere: no geodesic is shorter than the way on it.
const INNER_SPHERE: HaversineMeasure = HaversineMeasure::new(RADIUS * (1.0 - ECCENTRICITY_SQUARED));

/// Metres to a degree of longitude and to one of latitude, at this latitude.
fn per_degree(latitude: f64) -> [f64; 2] {
    let (sin, cos) = latitude.to_radians().sin_cos();
    let w = 1.0 - ECCENTRICITY_SQUARED * sin * sin;
    [
        (RADIUS * cos / w.sqrt()).to_radians(),
        (RADIUS * (1.0 - ECCENTRICITY_SQUARED) / (w * w.sqrt())).to_radians(),
    ]
}

/// No way so many degrees along and up is longer than this, in metres: a degree of longitude is longest
/// at the equator, one of latitude at a pole.
fn at_most(degrees: Coord<f64>) -> f64 {
    degrees.x.abs() * 111_320.0 + degrees.y.abs() * 111_695.0
}

/// The place that share of the way from `a` to `b`: at the end `b` itself, as the next side has it.
fn along(a: Coord<f64>, b: Coord<f64>, share: f64) -> Coord<f64> {
    if share == 1.0 { b } else { a + (b - a) * share }
}

/// Where the line from `a` to `b` is nearest to the origin, from 0 to 1, and the square of that
/// distance, in a plane with these scales.
fn foot(a: Coord<f64>, b: Coord<f64>, [x, y]: [f64; 2]) -> (f64, f64) {
    let (a, d) = ([a.x * x, a.y * y], [(b.x - a.x) * x, (b.y - a.y) * y]);
    let long = d[0] * d[0] + d[1] * d[1];
    let t = if long > 0.0 {
        (-(a[0] * d[0] + a[1] * d[1]) / long).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let [u, v] = [a[0] + t * d[0], a[1] + t * d[1]];
    (t, u * u + v * v)
}

/// A corner of one shape, and the least distance found so far.
struct Corner {
    at: Coord<f64>,
    /// Metres to a degree here.
    scale: [f64; 2],
    least: f64,
    /// No way shorter than `least` has fewer metres to a degree than these: it doesn't reach a
    /// latitude where a degree of longitude is shorter.
    floor: [f64; 2],
    /// `least` in degrees of longitude and of latitude, by `floor`.
    reach: [f64; 2],
    /// The place looked at last, given from this corner on, the bearing from it where it was measured,
    /// and what it is away at least.
    last: Option<(Coord<f64>, Option<f64>, f64)>,
}

impl Corner {
    fn new(at: Coord<f64>, least: f64) -> Self {
        let none = [0.0; 2];
        let mut corner = Corner {
            at,
            scale: per_degree(at.y),
            least,
            floor: none,
            reach: none,
            last: None,
        };
        corner.set(least);
        corner
    }

    fn set(&mut self, least: f64) {
        // A degree of latitude is shortest at the equator.
        let latitude = (RADIUS * (1.0 - ECCENTRICITY_SQUARED)).to_radians();
        let farthest = self.at.y.abs() + least / latitude;
        let longitude = if farthest < 90.0 {
            per_degree(farthest)[0]
        } else {
            0.0
        };
        self.least = least;
        self.floor = [longitude, latitude];
        self.reach = [least / longitude, least / latitude];
    }

    /// Whether the line between the two, given from this corner on, stays out of the box that `reach`
    /// spans, on every way round the globe.
    fn out_of_reach(&self, a: Coord<f64>, b: Coord<f64>) -> bool {
        let [x, y] = self.reach;
        let (west, east) = (a.x.min(b.x), a.x.max(b.x));
        a.y.min(b.y) > y
            || a.y.max(b.y) < -y
            || (west > x && east < 360.0 - x)
            || (east < -x && west > x - 360.0)
    }

    /// Whether every point between the two, given from this corner on, is at least `least` away.
    fn beyond(&self, a: Coord<f64>, b: Coord<f64>) -> bool {
        let near =
            |(there, _, metres)| metres - at_most(a - there).max(at_most(b - there)) >= self.least;
        self.last.is_some_and(near) || foot(a, b, self.floor).1 >= self.least * self.least
    }

    /// Takes the side in, each way round the globe on which it comes within 180 degrees.
    fn side(&mut self, side: Line<f64>) {
        let (a, b) = (side.start - self.at, side.end - self.at);
        if self.out_of_reach(a, b) {
            return;
        }
        let (west, east) = (a.x.min(b.x), a.x.max(b.x));
        let turns = if west >= -180.0 && east <= 180.0 {
            0..=0
        } else {
            ((-180.0 - east) / 360.0).ceil() as i32..=((180.0 - west) / 360.0).floor() as i32
        };
        for turn in turns {
            let turn = geo::coord! { x: 360.0 * f64::from(turn), y: 0.0 };
            let (a, b) = (a + turn, b + turn);
            if side.start == side.end {
                if !self.beyond(a, b) {
                    let metres = Geodesic.distance(Point(self.at), Point(side.start));
                    self.last = Some((a, None, metres));
                    self.found(metres);
                }
                continue;
            }
            // From far away a longer piece can have more than one nearest place.
            let pieces = (degrees(side) / 5.0).ceil();
            for n in 0..pieces as i32 {
                let end = |n: i32| along(a, b, f64::from(n) / pieces);
                self.piece(end(n), end(n + 1));
            }
        }
    }

    fn piece(&mut self, a: Coord<f64>, b: Coord<f64>) {
        if self.beyond(a, b) {
            return;
        }
        let long = at_most(b - a);
        if long < self.least / 8.0 {
            let away = INNER_SPHERE.distance(Point(self.at), Point(self.at + a));
            if away - long >= self.least {
                self.last = Some((a, None, away));
                return;
            }
        }
        let (mut t, _) = foot(a, b, self.scale);
        let mut last: Option<[f64; 2]> = None;
        for _ in 0..4 {
            let there = along(a, b, t);
            let mut place = Point(self.at + there);
            place.0.y = place.0.y.clamp(-90.0, 90.0); // The sum can round to past a pole.
            let (bearing, metres) = match self.last {
                Some((last, Some(bearing), metres)) if last == there => (bearing, metres),
                _ => place.geodesic_bearing_distance(Point(self.at)),
            };
            self.last = Some((there, Some(bearing), metres));
            self.found(metres);
            let ([x, y], (east, north)) = (per_degree(place.y()), bearing.to_radians().sin_cos());
            let [x, y] = [(b.x - a.x) * x, (b.y - a.y) * y];
            let long = x * x + y * y;
            // How fast the distance shrinks along the side, and how fast that changes: as in a
            // plane, then as the last two places tell it (from far away the globe bends it much).
            let slope = east * x + north * y;
            let bend = last
                .map(|[before, was]| (was - slope) / (t - before))
                .filter(|bend| *bend > 0.0)
                .unwrap_or(long / metres);
            let next = (t + slope / bend).clamp(0.0, 1.0);
            // A move this small changes the distance in its twelfth digit.
            if (next - t).abs() * long.sqrt() <= 1e-6 * metres {
                break;
            }
            (last, t) = (Some([t, slope]), next);
        }
        // Nearly opposite on the globe it can be least at an end that the walk leads away from.
        if self.least > 1.9e7 {
            for end in [a, b] {
                self.found(Geodesic.distance(Point(self.at), Point(self.at + end)));
            }
        }
    }

    fn found(&mut self, metres: f64) {
        if metres < self.least {
            self.set(metres);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::LineString;

    /// Spec (OGC 22-047r1, 10.9.15): no two points of the shapes are nearer to each other than the
    /// distance. Lines of three points, from streets to countries, up to the poles and across the
    /// 180th meridian, against pairs of points spread over them.
    #[test]
    fn no_two_points_are_nearer_than_the_distance() {
        let mut state = 1u64;
        let mut random = |most: f64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((state >> 33) as f64 / f64::from(1u32 << 31) * 2.0 - 1.0) * most
        };
        let mut apart = 0;
        for case in 0..240 {
            let size = [0.01, 1.0, 12.0][case % 3];
            let middle = [180.0 * f64::from(u8::from(case % 2 == 0)), random(89.0)];
            let mut line = || {
                let points = (0..3).map(|_| {
                    let x = middle[0] + random(size);
                    let y = (middle[1] + random(size)).clamp(-90.0, 90.0);
                    [if x > 180.0 { x - 360.0 } else { x }, y]
                });
                LineString::from(points.collect::<Vec<_>>())
            };
            // A line that jumps over the 180th meridian goes round the globe in degrees: left out.
            let [a, b] = [line(), line()];
            if [&a, &b]
                .iter()
                .any(|l| l.lines().any(|s| s.dx().abs() > 180.0))
            {
                continue;
            }
            let spread = |l: &LineString<f64>| -> Vec<Point<f64>> {
                let on = |s: Line<f64>| {
                    (0..=24).map(move |i| Point(s.start + s.delta() * (f64::from(i) / 24.0)))
                };
                l.lines().flat_map(on).collect()
            };
            let (p, q) = (spread(&a), spread(&b));
            let metres = metres_between(&a.into(), &b.into()).unwrap();
            let pairs = p
                .iter()
                .flat_map(|p| q.iter().map(|q| Geodesic.distance(*p, *q)));
            let nearest = pairs.fold(f64::INFINITY, f64::min);
            // Nor is it nearer than the gaps between those points allow.
            let gap = |spread: &[Point<f64>]| {
                let gaps = spread.windows(2).map(|w| Geodesic.distance(w[0], w[1]));
                gaps.fold(0.0, f64::max)
            };
            assert!(
                metres >= nearest - gap(&p) - gap(&q),
                "case {case}: {metres}, not {nearest}"
            );
            assert!(
                metres <= nearest * (1.0 + 1e-9),
                "case {case}: {metres}, not {nearest}"
            );
            apart += u32::from(metres > 0.0);
        }
        assert!(apart > 50, "{apart} pairs lie apart");
    }

    fn metres(a: &str, b: &str) -> Option<f64> {
        use wkt::TryFromWkt;
        let [a, b] = [a, b].map(|text| Geometry::try_from_wkt_str(text).unwrap());
        metres_between(&a, &b)
    }

    /// Spec (OGC 22-047r1, 10.9.15): the shortest distance is between any two points, so also between
    /// two inside their sides. A degree of latitude is shortest at the equator (WGS 84), where these
    /// two sides are nearest: 160 m less than from any corner. The least of GeographicLib's distances
    /// between points of the two.
    #[test]
    fn long_sides_can_be_nearest_between_their_corners() {
        let found = metres("LINESTRING(-160 -13, 160 7)", "LINESTRING(-160 -7, 160 13)").unwrap();
        assert!((found - 662_175.694_588_479).abs() < 1.0, "{found}");
    }

    /// Spec (OGC 22-047r1, 10.9.15), for shapes nearly opposite on the globe, where the distance is
    /// least at the ends of the sides: it is no more than that between any two corners.
    #[test]
    fn nearly_opposite_lines_are_no_farther_than_their_corners() {
        let [a, b] = [
            [[1.94, -40.75], [0.68, -37.46]],
            [[181.63, 37.62], [179.58, 39.44]],
        ]
        .map(|line| LineString::from(line.to_vec()));
        let corners = a
            .points()
            .flat_map(|p| b.points().map(move |q| Geodesic.distance(p, q)));
        let nearest = corners.fold(f64::INFINITY, f64::min);
        let metres = metres_between(&a.into(), &b.into()).unwrap();
        assert!(metres <= nearest * (1.0 + 1e-9), "{metres}, not {nearest}");
    }

    /// A shape is at the same place after a whole turn: these meet.
    #[test]
    fn longitudes_go_on_past_a_turn() {
        for (a, b) in [
            (
                "POINT(-179 0)",
                "POLYGON((180 -1, 182 -1, 182 1, 180 1, 180 -1))",
            ),
            ("LINESTRING(179 0, 181 0)", "LINESTRING(-180 -1, -180 1)"),
            ("POINT(0 0)", "MULTIPOINT((1440 0), (1 0))"),
        ] {
            assert_eq!(metres(a, b), Some(0.0), "{a} and {b}");
            assert_eq!(metres(b, a), Some(0.0), "{b} and {a}");
        }
    }

    /// There is no place past a pole, and none at a coordinate that isn't a number.
    #[test]
    fn a_place_off_the_globe_has_no_distance() {
        assert_eq!(metres("POINT(0 0)", "POINT(1 91)"), None);
        assert_eq!(
            metres("LINESTRING(0 0, 1 1)", "LINESTRING(5 5, 6 -90.5)"),
            None
        );
        let nowhere = Point::new(f64::NAN, 1.0).into();
        assert_eq!(metres_between(&Point::new(0.0, 0.0).into(), &nowhere), None);
    }
}
