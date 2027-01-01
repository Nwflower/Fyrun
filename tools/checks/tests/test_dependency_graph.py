"""Cargo metadata fixtures for production, test and optional dependency boundaries."""
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import check_dependencies


class DependencyGraph(unittest.TestCase):
    def test_dependency_kinds_and_transitive_isolation(self):
        def check(name, target, kind):
            dep = dict(name=target, kind=kind, rename="local_alias", target="cfg(windows)")
            package = dict(id=name, name=name, dependencies=[dep])
            metadata = dict(packages=[package], workspace_members=[name])
            return check_dependencies.violations_from_metadata(metadata)

        self.assertFalse(check("fyrun", "fyrun-testkit", "dev"))
        self.assertFalse(check("fyrun-arm64", "fyrun-machine-arm64", "dev"))
        self.assertFalse(check("fyrun-gpu-native", "fyrun-devices", None))
        self.assertTrue(check("fyrun", "fyrun-testkit", None))
        self.assertTrue(check("fyrun", "fyrun-testkit", "build"))
        self.assertTrue(check("fyrun-control", "fyrun-host", "build"))
        self.assertTrue(check("fyrun-devices", "fyrun-storage", None))
        graph = {"fyrun-host": {"fyrun-core"}, "fyrun-core": {"fyrun-devices"}}
        self.assertIn("forbidden production path: fyrun-host -> fyrun-core -> fyrun-devices",
                      list(check_dependencies.forbidden_paths(graph)))
        self.assertFalse(list(check_dependencies.forbidden_paths(check_dependencies.ALLOWLIST)))

    def test_control_transport_is_optional_and_requires_server(self):
        dep = dict(name="fyrun-host", rename="transport", optional=True)
        control = dict(id="c", name="fyrun-control", dependencies=[dep])
        metadata = dict(packages=[control], workspace_members=["c"])
        control["features"] = {"server": ["dep:transport"], "default": ["local"], "local": []}
        self.assertFalse(check_dependencies.violations_from_metadata(metadata))
        for extra in ({"default": ["remote"], "remote": ["server"]},
                      {"other": ["dep:transport"]}, {"server": []}):
            control["features"] = {"server": ["dep:transport"], **extra}
            self.assertTrue(check_dependencies.violations_from_metadata(metadata))
        control["features"] = {"server": ["dep:transport"]}
        dep["optional"] = False
        self.assertTrue(check_dependencies.violations_from_metadata(metadata))

    def test_arm64_fixtures_require_opt_in_and_test_only_consumers(self):
        testkit = "fyrun-testkit"
        features = {"arm64-fixtures": []}
        library = dict(id=testkit, name=testkit, features=features)
        for consumer in ("fyrun-arm64", "fyrun-machine-arm64", "fyrun-jit"):
            dep = dict(name=testkit, kind="dev", features=["arm64-fixtures"])
            package = dict(id=consumer, name=consumer, dependencies=[dep])
            metadata = dict(packages=[package, library], workspace_members=[consumer, testkit])
            self.assertFalse(check_dependencies.violations_from_metadata(metadata))
            dep["features"] = []
            self.assertTrue(check_dependencies.violations_from_metadata(metadata))
            dep["kind"] = None
            dep["features"] = ["arm64-fixtures"]
            self.assertTrue(check_dependencies.violations_from_metadata(metadata))
            dep["kind"] = "dev"
            features["default"] = ["arm64-fixtures"]
            self.assertTrue(check_dependencies.violations_from_metadata(metadata))
            del features["default"]
        for kind in (None, "build", "dev"):
            dep = dict(name=testkit, kind=kind, features=["arm64-fixtures"])
            cli = dict(id="fyrun", name="fyrun", dependencies=[dep])
            metadata = dict(packages=[cli, library], workspace_members=["fyrun", testkit])
            self.assertTrue(check_dependencies.violations_from_metadata(metadata))

    def test_portable_packages_exclude_platform_dependencies(self):
        for crate in ("fyrun-memory", "fyrun-control", "fyrun-machine-x86", "fyrun-machine-arm64",
                      "fyrun-arm64", "fyrun-jit", "fyrun"):
            self.assertIn(crate, check_dependencies.OS_AGNOSTIC_CRATES)
            for name in ("windows-sys", "kvm", "kvm-bindings", "kvm_ioctls"):
                package = dict(id=crate, name=crate, dependencies=[dict(name=name)])
                metadata = dict(packages=[package], workspace_members=[crate])
                issues = check_dependencies.violations_from_metadata(metadata)
                self.assertEqual(len(issues), 1)
                self.assertIn(f"forbidden OS-specific dependency {name}", issues[0])

    def test_rootstock_isolation_feature_target_and_reverse_refs(self):
        target = check_dependencies.ROOTSTOCK_TARGET
        dep = dict(name="fyrun-rootstock", optional=True, target=target)
        cli = dict(
            id="fyrun",
            name="fyrun",
            dependencies=[dep],
            features={"default": ["rootstock"], "rootstock": ["dep:fyrun-rootstock"]},
        )
        rs = dict(
            id="fyrun-rootstock",
            name="fyrun-rootstock",
            dependencies=[
                dict(name="fyrun-machine-arm64"),
                dict(name="fyrun-memory"),
                dict(name="fyrun-types"),
                dict(name="windows-sys", target=target),
            ],
        )
        metadata = dict(packages=[cli, rs], workspace_members=["fyrun", "fyrun-rootstock"])
        self.assertFalse(check_dependencies.violations_from_metadata(metadata))

        # Must remain optional, Windows x64 target-gated, and owned exclusively by feature rootstock.
        for mutate in (
            lambda: dep.update(optional=False),
            lambda: dep.update(target=None),
            lambda: cli.update(features={"rootstock": []}),
            lambda: cli.update(features={"rootstock": ["dep:fyrun-rootstock"], "extra": ["dep:fyrun-rootstock"]}),
        ):
            dep.update(optional=True, target=target)
            cli["features"] = {"default": ["rootstock"], "rootstock": ["dep:fyrun-rootstock"]}
            mutate()
            self.assertTrue(check_dependencies.violations_from_metadata(metadata))
        dep.update(optional=True, target=target)
        cli["features"] = {"default": ["rootstock"], "rootstock": ["dep:fyrun-rootstock"]}

        # fyrun-rootstock may not pull untargeted windows-sys, other external crates, or extra workspace crates.
        for bad_dep in (
            dict(name="windows-sys", target=None),
            dict(name="serde", target=target),
            dict(name="fyrun-host"),
        ):
            bad_rs = dict(rs, dependencies=[*rs["dependencies"][:-1], bad_dep])
            meta = dict(packages=[cli, bad_rs], workspace_members=["fyrun", "fyrun-rootstock"])
            self.assertTrue(check_dependencies.violations_from_metadata(meta), bad_dep)

        # No other crate may depend on fyrun-rootstock in normal, dev, or build dependencies.
        for consumer in ("fyrun-machine-arm64", "fyrun-memory", "fyrun-testkit"):
            for kind in (None, "dev", "build"):
                pkg = dict(id=consumer, name=consumer, dependencies=[dict(name="fyrun-rootstock", kind=kind)])
                meta = dict(packages=[pkg, rs], workspace_members=[consumer, "fyrun-rootstock"])
                self.assertTrue(check_dependencies.violations_from_metadata(meta), (consumer, kind))
