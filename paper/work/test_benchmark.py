import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from benchmark import Benchmark, Timing, parse_args


class BriBenchmarkTests(unittest.TestCase):
    def test_bri_index_and_queries_preserve_existing_source_index(self) -> None:
        with TemporaryDirectory(prefix="qbix bri ") as directory:
            root = Path(directory)
            bam = root / "source.bam"
            bam.write_bytes(b"source BAM")
            source_index = bam.with_suffix(".bam.bri")
            source_index.write_bytes(b"user index\n")
            bri = root / "bri"
            bri.write_text(
                '#!/bin/sh\n'
                'set -eu\n'
                'test -f "$2"\n'
                'case "$1" in\n'
                '  index) printf "benchmark index\\n" > "$2.bri" ;;\n'
                '  get) cat "$2.bri" ;;\n'
                '  *) exit 1 ;;\n'
                'esac\n'
            )
            bri.chmod(0o755)
            names = root / "names.txt"
            names.write_text("read_a\n")
            argv = [
                "benchmark.py", "index", str(bam), "--run-id", "trial",
                "--dataset-id", "example", "--output-root", str(root / "output"),
                "--tools", "bri",
            ]
            tools = {
                "BRI": str(bri), "QBIX": sys.executable,
                "SAMTOOLS": sys.executable, "TIME_BIN": sys.executable,
            }
            with patch.object(sys, "argv", argv), patch.dict(os.environ, tools):
                args = parse_args()
                indexer = Benchmark(args)
                indexer.qbix_layouts.clear()

                def measure_bri(command, **_):
                    subprocess.run(command, check=True)
                    return Timing(0, 0, 0, 0, 0)

                with patch.object(indexer, "measure", side_effect=measure_bri):
                    indexer.benchmark_index()

                self.assertEqual(source_index.read_bytes(), b"user index\n")
                self.assertEqual(bam.read_bytes(), b"source BAM")
                reader = Benchmark(args)
                reader.require_bri_index()
                self.assertTrue(reader.bri_index.is_relative_to(reader.out))
                _, _, command = reader.query_command("bri", names)
                result = subprocess.run(command, check=True, capture_output=True)
                self.assertEqual(result.stdout, b"benchmark index\n")
