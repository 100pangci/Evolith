# SPDX-License-Identifier: MPL-2.0
"""Export a reproducible snapshot without copying workspaces or executables."""
from contextlib import ExitStack, closing
import platform_support as host
import os
from pathlib import Path
import sqlite3
import tempfile
from zipfile import ZIP_DEFLATED, ZipFile


FILES = {
    "experiment.json", "model.json", "genome.json", "suite.snapshot.json", "probe-report.json",
    "search-space.json", "frontier-plan.json", "report.json", "profile.json", "fingerprint.json",
    "generations.json", "control.json", "progress.json",
}


def export_experiment(state, output):
    state = state.resolve(strict=True)
    if not state.is_dir():
        raise ValueError("experiment state must be a directory")
    roots = [state, *(path for path in sorted(state.iterdir()) if not path.is_symlink() and
                       path.is_dir() and (path / "suite.snapshot.json").is_file())]
    with ExitStack() as stack:
        for directory in roots:
            lock = stack.enter_context((directory / "experiment.lock").open("a+b"))
            host.lock_file(lock, shared=True, blocking=False)
        temporary = stack.enter_context(tempfile.TemporaryDirectory(dir=output.parent))
        staged = Path(temporary) / "export.zip"
        with ZipFile(staged, "w", compression=ZIP_DEFLATED) as archive:
            for index, directory in enumerate(roots):
                paths = [directory / name for name in sorted(FILES)]
                for name in ("genomes", "traces", "strategies"):
                    subdirectory = directory / name
                    if subdirectory.is_dir() and not subdirectory.is_symlink():
                        paths.extend(sorted(subdirectory.glob("*")))
                for path in paths:
                    if path.is_file() and not path.is_symlink():
                        archive.write(path, path.relative_to(state))
                ledger = directory / "experiment.sqlite3"
                if ledger.is_file() and not ledger.is_symlink():
                    snapshot = staged.with_name(f"ledger-{index}.sqlite3")
                    with (
                        closing(sqlite3.connect(ledger.as_uri() + "?mode=ro", uri=True)) as source,
                        closing(sqlite3.connect(snapshot)) as target,
                    ):
                        source.backup(target)
                    archive.write(snapshot, ledger.relative_to(state))
        staged.chmod(0o600)
        os.link(staged, output)
    return {"archive": str(output), "mode": "experiment_export"}
