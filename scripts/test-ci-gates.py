#!/usr/bin/env python3
"""用可逆的最小错误验证门禁本身，所有替身只在测试进程中生效。"""
import contextlib
import io
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import ci_local
import ci_surface
import ci_workflow


class Gates(unittest.TestCase):
    def test_exact_name_and_target_are_bound(self):
        cmd = "./scripts/ci-assert-tests-ran.sh a::b cargo test -p example --bin demo --locked a::b -- --exact"

        def parse(command):
            return ci_workflow.targets({"jobs": {"x": {"steps": [{"run": command}]}}})

        self.assertEqual(list(parse(cmd).values()), [[("a::b", False)]])
        for malformed in ("", cmd.replace(" --exact", ""), cmd.replace("locked a::b", "locked b::c"),
                          cmd.replace("--bin demo", ""), cmd.split("a::b ", 1)[1], cmd + "\n" + cmd):
            with self.assertRaises(ValueError):
                parse(malformed)

    def test_absent_or_ignored_tests_cannot_pass(self):
        workflow = ci_workflow.document()
        groups = ci_workflow.targets(workflow)
        self.assertTrue(all(groups.values()))
        names = {name for rows in groups.values() for name, _ in rows}
        with patch.object(ci_workflow, "listing", return_value=names):
            with self.assertRaises(ValueError):
                ci_workflow.check_names(workflow)
        with patch.object(ci_workflow, "listing", return_value=set()):
            with self.assertRaises(ValueError):
                ci_workflow.check_names(workflow)

    def test_rust_listing_is_not_empty_or_truncated(self):
        with patch.object(subprocess, "check_output", return_value="0 tests, 0 benchmarks\n"):
            self.assertEqual(ci_workflow.listing([], True), set())
            with self.assertRaises(ValueError):
                ci_workflow.listing([])
        with patch.object(subprocess, "check_output", return_value="x: test\n2 tests, 0 benchmarks\n"):
            with self.assertRaises(ValueError):
                ci_workflow.listing([], True)

    def test_runtime_assertion_rejects_zero_or_wrong_name(self):
        script = Path(__file__).with_name("ci-assert-tests-ran.sh")

        def run(output):
            return subprocess.run([script, "a::b", "printf", "%s", output],
                                  capture_output=True, text=True).returncode

        valid = "test a::b ... ok\ntest result: ok. 1 passed; 0 failed;\n"
        self.assertEqual(run(valid), 0)
        self.assertNotEqual(run(valid.replace("1 passed", "0 passed")), 0)
        self.assertNotEqual(run(valid.replace("a::b", "a::c")), 0)
        self.assertNotEqual(run(valid.replace("... ok", "... ok_extra")), 0)

    def test_advisory_refresh_retries_only_network_failures(self):
        fetch = runpy.run_path(str(Path(__file__).with_name("ci-check-advisories.py")))["fetch_report"]
        cmd = ["cargo", "audit", "--json"]
        net = "couldn't fetch advisory database: error sending request for url"
        outage = subprocess.CompletedProcess(cmd, 1, "", net)
        with (patch.object(subprocess, "run") as run, patch("time.sleep") as pause,
              contextlib.redirect_stderr(io.StringIO())):
            run.side_effect = [outage, subprocess.CompletedProcess(cmd, 0, '{"fresh":true}', "")]
            self.assertEqual(fetch(), {"fresh": True})
            self.assertEqual(run.call_count, 2)
            self.assertTrue(all(c.args[0] == cmd for c in run.call_args_list))
            pause.assert_called_once()
            run.side_effect = None
            for output, err, expected in [("", net, 3), ("", "bad lockfile", 1),
                                          ('{"vulnerabilities":{}}', net, 1)]:
                run.reset_mock()
                run.return_value = subprocess.CompletedProcess(cmd, 1, output, err)
                with self.assertRaises(subprocess.CalledProcessError):
                    fetch()
                self.assertEqual(run.call_count, expected)

    def test_public_gate_rejects_test_or_comment_only(self):
        runtime = ci_surface.RUNTIME + "/lib.rs"
        contracts = ci_surface.CONTRACTS + "/lib.rs"
        sample = """
pub fn live_entry() {}
pub fn orphan() {}
// orphan();
const DOC: &str = r#"orphan()"#;
#[cfg(test)]
mod tests { fn helper() { orphan(); } }
pub fn other() { live_entry(); }
"""
        src = {runtime: ci_surface.production(sample), contracts: "pub struct Kind; fn read(x: Kind) {}"}
        findings = ci_surface.wired(src)
        self.assertIn(f"fn orphan @ {runtime}", findings)
        self.assertNotIn(f"fn live_entry @ {runtime}", findings)

    def test_config_requires_real_field_read(self):
        mock = "\n".join(f"struct {n}Config {{ value: bool, }}" for n in
                         ("Bridge", "Jarvis", "Continuous", "Llm", "Multimodal"))
        sample = mock + "\nfn load() { cfg.value = true; }\n#[test] fn test() { assert!(cfg.value); }"
        self.assertEqual(len(ci_surface.configs({"test.rs": ci_surface.production(sample)})), 5)
        self.assertFalse(ci_surface.configs({"test.rs": ci_surface.production(sample + "\nfn use_it() { f(cfg.value); }")}))

    def test_new_or_stale_baselines_fail(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stderr(io.StringIO()):
            base = Path(directory) / "baseline"
            base.write_text("# reason\nold\n")
            self.assertEqual(ci_surface.compare({"old"}, base, False), 0)
            self.assertEqual(ci_surface.compare({"old", "new"}, base, False), 1)
            self.assertEqual(ci_surface.compare(set(), base, False), 1)

    def test_local_runner_preserves_failures_and_future_steps(self):
        docs = {"jobs": {name: {"steps": [{"name": "test", "run": "true"}]}
                         for name in ["rust", "integration", "supply-chain"]}}
        docs["jobs"]["rust"]["steps"].append({"name": "inserted", "run": "false | true"})
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaisesRegex(SystemExit, "inserted"):
            ci_local.run_workflow(docs, False)
        self.assertIn("[OK] supply-chain / test", out.getvalue())


if __name__ == "__main__":
    unittest.main(verbosity=2)
