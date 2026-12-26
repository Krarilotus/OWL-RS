"""Geographica 2's real-world part (benches/breadth/geographica2): every store gets data and queries in GeoSPARQL's own form."""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import isolation  # noqa: E402
from suitekit import workloads  # noqa: E402

ROOT = Path(__file__).resolve().parents[3]
READS = ("benches/breadth/geographica2/", "benches/suite/suitekit/")
PREFIX, WKT = "<http://www.opengis.net/def/crs/EPSG/4326> ", "^^<http://www.opengis.net/ont/geosparql#wktLiteral>"


def plan(tier: str) -> workloads.Plan:
    return workloads.plans(ROOT, "geographica2", [tier], {})[0]


class RealWorld(unittest.TestCase):
    @unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "the preparation is a bash script")
    def test_the_data_a_store_loads_names_no_reference_system(self):
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp) / "data/geographica2"
            (data / "real").mkdir(parents=True)
            for name in ("corine", "gag", "geonames", "hotspots", "linkedgeodata", "dbpedia", "generator_512", "census.new_york_roads.rdf.NO_CRS"):
                (data / f"real/{name}.nt").write_text(f'<e:{name}> <e:asWKT> "{PREFIX}POINT(21.5 40.2)"{WKT} .\n', encoding="utf-8")
            (data / "scalability-10m.nt").write_text("<e:s> <e:p> <e:o> .\n", encoding="utf-8")
            subprocess.run(["bash", str(ROOT / "benches/breadth/geographica2/prepare.sh")], check=True, capture_output=True,
                           env=isolation.environment(NRESE_BREADTH=tmp))
            (path,) = plan("real").inputs
            lines = (data / Path(path).name).read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 6)
        self.assertIn(f'<e:gag> <e:asWKT> "POINT(21.5 40.2)"{WKT} <http://geographica.di.uoa.gr/dataset/gag> .', lines)
        self.assertFalse([line for line in lines if PREFIX in line])

    def test_no_query_is_in_one_store_s_dialect(self):
        for tier in ("real", "census"):
            for query in sorted(plan(tier).queries.glob("*.rq")):
                with self.subTest(query.name):
                    text = query.read_text(encoding="utf-8")
                    self.assertNotRegex(text, r"\bext:\w+\(")
                    if "geof:buffer(" in text or "geof:distance(" in text:
                        self.assertIn("uom/OGC/1.0/metre", text)
