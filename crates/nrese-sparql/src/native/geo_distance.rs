//! The distance in metres between two shapes whose coordinates are degrees (CRS84): the shortest
//! geodesic between any two of their points (OGC 22-047r1, 10.9.15), on the WGS 84 ellipsoid.
//!
//! A side is straight in degrees, as the relations read it, and longitudes may go on past 180: a
//! shape is where it is after any whole turn. Two shapes that don't meet are nearest at a corner of
//! one of them, but for sides of many degrees, which the flattened globe bends towards each other
//! between their ends. So each corner, and each place ten degrees further along a side of more than
//! 30, is held against the other's sides.
//!
//! A geodesic costs as much as a dozen looks by a formula that is off by less than [`OFF`]. So the
//! shapes are searched twice: first by the formula alone, which tells about how near they are, then
//! for the places that can still be the nearest, and only these are measured. On sides of many
//! degrees a few millionths of the distance can be lost, else nothing that a number shows.

use geo::{
    BoundingRect, Coord, CoordsIter, Distance, Geodesic, GeodesicBearing, Geometry,
    HaversineMeasure, Line, LinesIter, MapCoords, Point, Relate,
};

const RADIUS: f64 = 6_378_137.0;
const FLATTENING: f64 = 1.0 / 298.257_223_563;
const ECCENTRICITY_SQUARED: f64 = FLATTENING * (2.0 - FLATTENING);

/// More than [`Corner::about`] is off, as a share of the distance: 1.3e-5 was the most found.
const OFF: f64 = 5e-5;

/// Nowhere is the globe bent more than this sphere: no geodesic is shorter than the way on it.
const INNER_SPHERE: HaversineMeasure = HaversineMeasure::new(RADIUS * (1.0 - ECCENTRICITY_SQUARED));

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
    for turn in (first..=last).filter(|turn| *turn != 0) {
        let by = 360.0 * f64::from(turn);
        let there = b.map_coords(|c| geo::coord! { x: c.x + by, y: c.y });
        if a.relate(&there).is_intersects() {
            return Some(0.0);
        }
    }
    let (about, _) = search(a, b, f64::INFINITY, false);
    let (_, nearest) = search(a, b, about * (1.0 + 4.0 * OFF), true);
    let metres = nearest.map_or(about, |pair| pair.metres);
    metres.is_finite().then_some(metres)
}

/// Whether each coordinate is a place on the globe, within ten turns of it (so that a side's pieces
/// can be counted).
pub(super) fn on_globe(shape: &Geometry<f64>) -> bool {
    let within = |c: Coord<f64>| c.x.abs() <= 3_600.0 && c.y.abs() <= 90.0;
    shape.coords_iter().all(within)
}

/// Two places and the geodesic between them.
#[derive(Clone, Copy)]
struct Pair {
    ends: [Coord<f64>; 2],
    metres: f64,
}

/// How near the shapes are, or `bound` if that is less: by the formula, or measured, and then with the
/// nearest pair.
fn search(a: &Geometry<f64>, b: &Geometry<f64>, bound: f64, measured: bool) -> (f64, Option<Pair>) {
    let (mut least, mut nearest) = (bound, None);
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
            let mut corner = Corner::new(at, least * ahead, measured, nearest);
            if least.is_infinite() {
                // The side that looks nearest goes first: most others then lie out of reach.
                let mut first = (f64::INFINITY, None);
                each_side(to, &mut |side| {
                    let (_, square) = foot(side.start - at, side.end - at, corner.scale);
                    if square < first.0 {
                        first = (square, Some(side));
                    }
                });
                first.1.into_iter().for_each(|side| corner.side(side));
            }
            each_side(to, &mut |side| corner.side(side));
            least = least.min(corner.least);
            nearest = corner.nearest;
            last = Some((at, corner.least));
        };
        from.coords_iter().for_each(&mut hold);
        each_side(from, &mut |side| {
            let long = degrees(side);
            let n = if measured && long > 30.0 {
                (long / 10.0).ceil() as i32
            } else {
                1
            };
            (1..n).for_each(|i| hold(along(side.start, side.end, f64::from(i) / f64::from(n))));
        });
    }
    (least, nearest)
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

/// How many degrees a side is long, along or up.
fn degrees(side: Line<f64>) -> f64 {
    side.dx().abs().max(side.dy().abs())
}

/// The place that share of the way from `a` to `b`: at the end `b` itself, as the next side has it.
fn along(a: Coord<f64>, b: Coord<f64>, share: f64) -> Coord<f64> {
    if share == 1.0 { b } else { a + (b - a) * share }
}

/// No way so many degrees along and up is longer than this, in metres: a degree of longitude is longest
/// at the equator, one of latitude at a pole.
fn at_most(degrees: Coord<f64>) -> f64 {
    degrees.x.abs() * 111_320.0 + degrees.y.abs() * 111_695.0
}

/// Metres to a degree of longitude and to one of latitude, at the latitude of this sine and cosine.
fn per_degree((sin, cos): (f64, f64)) -> [f64; 2] {
    let w = 1.0 - ECCENTRICITY_SQUARED * sin * sin;
    [
        (RADIUS * cos / w.sqrt()).to_radians(),
        (RADIUS * (1.0 - ECCENTRICITY_SQUARED) / (w * w.sqrt())).to_radians(),
    ]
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

/// What a look from a place at the corner tells: the metres, and the way there as east and north, one
/// long together.
type Look = (f64, [f64; 2]);

/// A corner of one shape, and how near the other is to it as far as is known. Places on the other are
/// given from this corner on.
struct Corner {
    at: Coord<f64>,
    /// The sine and cosine of its latitude, and the metres to a degree there.
    trig: (f64, f64),
    scale: [f64; 2],
    least: f64,
    /// No way shorter than `least` has fewer metres to a degree than these: it doesn't reach a
    /// latitude where a degree of longitude is shorter.
    floor: [f64; 2],
    /// `least` in degrees of longitude and of latitude, by `floor`.
    reach: [f64; 2],
    /// The place looked at last, and what it is away at least.
    last: Option<(Coord<f64>, f64)>,
    /// Whether what can be the nearest is measured, the place measured last, and the nearest pair.
    measured: bool,
    seen: Option<(Coord<f64>, f64)>,
    nearest: Option<Pair>,
}

impl Corner {
    fn new(at: Coord<f64>, least: f64, measured: bool, nearest: Option<Pair>) -> Self {
        let trig = at.y.to_radians().sin_cos();
        let mut corner = Corner {
            at,
            trig,
            scale: per_degree(trig),
            least,
            floor: [0.0; 2],
            reach: [0.0; 2],
            last: None,
            measured,
            seen: None,
            nearest,
        };
        corner.set(least);
        corner
    }

    fn set(&mut self, least: f64) {
        // A degree of latitude is shortest at the equator.
        let latitude = (RADIUS * (1.0 - ECCENTRICITY_SQUARED)).to_radians();
        let farthest = self.at.y.abs() + least / latitude;
        let longitude = if farthest < 90.0 {
            per_degree(farthest.to_radians().sin_cos())[0]
        } else {
            0.0
        };
        self.least = least;
        self.floor = [longitude, latitude];
        self.reach = [least / longitude, least / latitude];
    }

    /// Whether the line between the two stays out of the box that `reach` spans, on every way round
    /// the globe.
    fn out_of_reach(&self, a: Coord<f64>, b: Coord<f64>) -> bool {
        let [x, y] = self.reach;
        let (west, east) = (a.x.min(b.x), a.x.max(b.x));
        a.y.min(b.y) > y
            || a.y.max(b.y) < -y
            || (west > x && east < 360.0 - x)
            || (east < -x && west > x - 360.0)
    }

    /// Whether every place between the two is at least `least` away.
    fn beyond(&self, a: Coord<f64>, b: Coord<f64>) -> bool {
        self.last
            .is_some_and(|(there, away)| away - farther_end(a, b, there) >= self.least)
            || foot(a, b, self.floor).1 >= self.least * self.least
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
        // From far away a longer piece can have more than one nearest place.
        let pieces = (degrees(side) / 5.0).ceil().max(1.0);
        for turn in turns {
            let turn = geo::coord! { x: 360.0 * f64::from(turn), y: 0.0 };
            let end = |n: i32| along(a + turn, b + turn, f64::from(n) / pieces);
            (0..pieces as i32).for_each(|n| self.piece(end(n), end(n + 1)));
        }
    }

    fn piece(&mut self, a: Coord<f64>, b: Coord<f64>) {
        if self.beyond(a, b) {
            return;
        }
        let (t, _) = foot(a, b, self.scale);
        if self.least > 1e7 {
            // Farther than the formula goes a sphere can still rule the piece out.
            let there = along(a, b, t);
            let away = INNER_SPHERE.distance(Point(self.at), Point(self.at + there));
            if away - farther_end(a, b, there) >= self.least {
                self.last = Some((there, away));
                return;
            }
        }
        let (mut metres, mut t, mut slope) = self.walk(a, b, t, 1e-3, Self::about);
        if metres > 1.9e7 {
            // Nearly opposite it can be least at an end that the walk leads away from.
            for (end, there, out) in [(0.0, a, -1.0), (1.0, b, 1.0)] {
                let (away, _) = self.about(there, self.latitude(there));
                if away < metres {
                    (metres, t, slope) = (away, end, out);
                }
            }
        }
        let there = along(a, b, t);
        self.last = Some((there, metres * (1.0 - OFF)));
        if metres * (1.0 - OFF) >= self.least {
            return;
        }
        // At an end from which the way leads clearly off the piece there is nothing to walk.
        let off = a == b || (t == 0.0 && slope < -0.02) || (t == 1.0 && slope > 0.02);
        match (self.measured, off) {
            (false, _) if metres < self.least => self.set(metres),
            (false, _) => {}
            (true, true) => self.measure(there),
            (true, false) => _ = self.walk(a, b, t, 1e-6, Self::geodesic),
        }
    }

    /// From that share of the piece on along it, until a look says that the way to the corner stands
    /// square to it, or leads off its end, but for so small a share of the distance. Tells the metres
    /// and the share of the nearest place looked from, and the cosine between the piece and the way.
    fn walk(
        &mut self,
        a: Coord<f64>,
        b: Coord<f64>,
        mut t: f64,
        fine: f64,
        look: fn(&mut Self, Coord<f64>, (f64, f64)) -> Look,
    ) -> (f64, f64, f64) {
        let (mut nearest, mut last) = ((f64::INFINITY, t, 0.0), None::<[f64; 2]>);
        for _ in 0..4 {
            let there = along(a, b, t);
            let trig = self.latitude(there);
            let (metres, [east, north]) = look(self, there, trig);
            let [x, y] = per_degree(trig);
            let [x, y] = [(b.x - a.x) * x, (b.y - a.y) * y];
            let long = (x * x + y * y).sqrt();
            let slope = east * x + north * y;
            if metres < nearest.0 {
                nearest = (metres, t, slope / long);
            }
            // How fast the distance shrinks along the piece, and how fast that changes: as in a plane,
            // then as the last two places tell it (from far away the globe bends it much).
            let bend = last
                .map(|[before, was]| (was - slope) / (t - before))
                .filter(|bend| *bend > 0.0)
                .unwrap_or(long * long / metres);
            let next = (t + slope / bend).clamp(0.0, 1.0);
            let far = (next - t).abs() * long > fine * metres;
            if !far {
                break;
            }
            (last, t) = (Some([t, slope]), next);
        }
        nearest
    }

    /// The sine and cosine of that place's latitude. The sum can round to past a pole.
    fn latitude(&self, there: Coord<f64>) -> (f64, f64) {
        (self.at.y + there.y)
            .clamp(-90.0, 90.0)
            .to_radians()
            .sin_cos()
    }

    /// The look by the formula of Andoyer and Lambert, the way on a sphere corrected to the first order
    /// in the flattening. It fails for places nearly opposite: past 15,000 km the geodesic is taken.
    fn about(&mut self, there: Coord<f64>, (sin, cos): (f64, f64)) -> Look {
        let (corner_sin, corner_cos) = self.trig;
        let (turn_sin, turn_cos) = (-there.x).to_radians().sin_cos();
        let east = corner_cos * turn_sin;
        let north = cos * corner_sin - sin * corner_cos * turn_cos;
        let across = (east * east + north * north).sqrt();
        let ahead = sin * corner_sin + cos * corner_cos * turn_cos;
        let way = across.atan2(ahead);
        if way > 2.35 {
            return self.geodesic(there, (sin, cos));
        }
        if across == 0.0 {
            return (0.0, [0.0; 2]);
        }
        let ratio = across / way;
        let sum = (3.0 * ratio - 1.0) / (1.0 + ahead) * ((sin + corner_sin) / 2.0).powi(2);
        let difference = (3.0 * ratio + 1.0) * (1.0 + ahead) / (across * across)
            * ((sin - corner_sin) / 2.0).powi(2);
        let metres = RADIUS * way * (1.0 + FLATTENING * (sum - difference));
        (metres, [east / across, north / across])
    }

    /// The look by the geodesic.
    fn geodesic(&mut self, there: Coord<f64>, _: (f64, f64)) -> Look {
        let place = self.place(there);
        let (bearing, metres) = Point(place).geodesic_bearing_distance(Point(self.at));
        self.found(there, place, metres);
        let (east, north) = bearing.to_radians().sin_cos();
        (metres, [east, north])
    }

    /// Measures the place, if it wasn't just now and isn't the other end of the nearest pair.
    fn measure(&mut self, there: Coord<f64>) {
        let place = self.place(there);
        let known = self.seen.is_some_and(|(seen, _)| seen == there)
            || self
                .nearest
                .is_some_and(|pair| pair.ends == [place, self.at]);
        if !known {
            self.found(
                there,
                place,
                Geodesic.distance(Point(self.at), Point(place)),
            );
        }
    }

    fn place(&self, there: Coord<f64>) -> Coord<f64> {
        let place = self.at + there;
        geo::coord! { x: place.x, y: place.y.clamp(-90.0, 90.0) }
    }

    fn found(&mut self, there: Coord<f64>, place: Coord<f64>, metres: f64) {
        self.seen = Some((there, metres));
        if self.measured && self.nearest.is_none_or(|pair| metres < pair.metres) {
            self.nearest = Some(Pair {
                ends: [self.at, place],
                metres,
            });
        }
        if metres < self.least {
            self.set(metres);
        }
    }
}

/// The way from that place to the farther end of the piece, or more.
fn farther_end(a: Coord<f64>, b: Coord<f64>, there: Coord<f64>) -> f64 {
    at_most(a - there).max(at_most(b - there))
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

    /// What the first search rests on: up to 15,000 km the formula is off by less than `OFF`, from a
    /// step to half the globe, at every latitude, but for a nanometre of rounding.
    #[test]
    fn the_formula_is_off_by_less_than_it_is_trusted() {
        let mut apart = 0;
        for i in 0..30_000 {
            let share = |step: f64| (f64::from(i) * step).fract();
            let at = geo::coord! { x: 0.0, y: share(0.754_877_666) * 180.0 - 90.0 };
            let size = 10f64.powf(share(0.569_840_291) * 6.3 - 4.0);
            let there = geo::coord! {
                x: (share(0.618_033_989) * 2.0 - 1.0) * size,
                y: ((share(0.414_213_562) * 2.0 - 1.0) * size).clamp(-90.0 - at.y, 90.0 - at.y),
            };
            let metres = Geodesic.distance(Point(at), Point(at + there));
            let mut corner = Corner::new(at, f64::INFINITY, false, None);
            let (about, _) = corner.about(there, corner.latitude(there));
            assert!(
                (about - metres).abs() <= OFF / 2.0 * metres + 1e-9,
                "{at:?} {there:?}: {about}, not {metres}"
            );
            apart += u32::from(metres > 1e6 && metres < 1.4e7);
        }
        assert!(apart > 3_000, "{apart} far apart");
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
