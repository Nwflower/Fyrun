"""Use a configured LLVM installation or normal executable discovery."""

import os
import shutil


def llvm(name):
    executable = shutil.which(name, path=os.environ.get("CLANG_BIN") or None)
    if not executable:
        raise FileNotFoundError(f"Missing {name}. Set CLANG_BIN or add LLVM to PATH.")
    return executable
