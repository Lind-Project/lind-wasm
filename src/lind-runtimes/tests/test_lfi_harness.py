#!/usr/bin/env python3
"""Focused tests for LFI compiler and test-harness target selection."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "scripts" / "test"))
import test_runner
from harnesses import gratetestreport, wasmtestreport


class LfiHarnessTests(unittest.TestCase):
    def test_target_parsers_and_flat_harness_failures(self):
        with patch.object(sys, "argv", ["test_runner.py", "--target", "lfi"]):
            self.assertEqual(test_runner.parse_args().target, "lfi")
        self.assertEqual(wasmtestreport.parse_arguments(["--target", "lfi"]).target, "lfi")
        with patch.object(gratetestreport, "TARGET_KIND", "wasm"):
            self.assertEqual(gratetestreport.parse_arguments(["--lfi"]).target, "lfi")
        self.assertEqual(test_runner.report_failure_count({
            "test_cases": {"grate": {"status": "Failure"}},
            "number_of_failures": 1,
        }), 1)

    def test_expected_failure_does_not_count_an_lfi_timeout_as_success(self):
        with tempfile.TemporaryDirectory() as tmp:
            guest = Path(tmp) / "test.lfi"
            guest.touch()
            result = wasmtestreport.get_empty_result()
            with (
                patch.object(wasmtestreport, "TARGET_KIND", "lfi"),
                patch.object(wasmtestreport, "compile_and_run_native",
                             return_value=(False, "", 1, None, {})),
                patch.object(wasmtestreport, "compile_c_to_wasm",
                             return_value=(guest, "", 0.1)),
                patch.object(wasmtestreport, "run_compiled_wasm",
                             return_value=("timeout", "timed out", None)),
            ):
                wasmtestreport.test_single_file_unified(
                    Path(tmp) / "test.c", result, test_mode="fail",
                )
            self.assertEqual(result["number_of_success"], 0)
            self.assertEqual(result["number_of_failures"], 1)

    def test_executable_dependencies_compile_outside_source_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "sources" / "hello.c"
            source.parent.mkdir()
            source.write_text("int main(void) { return 0; }\n")
            lindfs = root / "lindfs"

            def compile_dependency(path, allow_precompiled=False):
                self.assertNotEqual(path.parent, source.parent)
                self.assertEqual(path.read_text(), source.read_text())
                artifact = path.with_suffix(".lfi")
                artifact.write_text("guest")
                return artifact, "", 0.1

            with (
                patch.object(wasmtestreport, "TARGET_KIND", "lfi"),
                patch.object(wasmtestreport, "LINDFS_ROOT", lindfs),
                patch.object(wasmtestreport, "compile_c_to_wasm", side_effect=compile_dependency),
            ):
                wasmtestreport.create_required_executables({"bin/hello": source})
            self.assertEqual((lindfs / "bin" / "hello").read_text(), "guest")
            self.assertFalse(source.with_suffix(".lfi").exists())

    def test_compiler_stages_static_pie_and_rejects_libraries(self):
        script = ROOT / "scripts" / "bin" / "lind_compile"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "example.c"
            source.write_text("int main(void) { return 0; }\n")
            compiler = root / "fake-cc"
            compiler.write_text(
                "#!/usr/bin/env python3\n"
                "import pathlib, sys\n"
                "out = pathlib.Path(sys.argv[sys.argv.index('-o') + 1])\n"
                "out.write_text('guest')\n"
                "out.with_suffix('.args').write_text('\\n'.join(sys.argv[1:]))\n"
            )
            compiler.chmod(0o755)
            env = {**os.environ, "LIND_WASM_ROOT": str(root), "LFI_CC": str(compiler)}
            subprocess.run(
                [str(script), "--target=lfi", str(source), "--", "-lm"],
                env=env, check=True, capture_output=True, text=True,
            )
            self.assertEqual((root / "lindfs" / "example.lfi").read_text(), "guest")
            flags = (root / "example.args").read_text().splitlines()
            self.assertIn("-static-pie", flags)
            self.assertIn("-lm", flags)
            result = subprocess.run(
                [str(script), "--lfi", "--compile-library", str(source)],
                env=env, capture_output=True, text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not support", result.stderr)


if __name__ == "__main__":
    unittest.main()
