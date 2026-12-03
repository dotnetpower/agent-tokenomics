"""Loaded automatically by Python when this directory is on PYTHONPATH (set by `tokprof run`).

It first runs any other sitecustomize module the interpreter would have loaded, then installs the tokprof hook.
Everything is wrapped so a failure here can never stop the application from starting.
"""

import importlib.util
import os
import sys

_here = os.path.dirname(os.path.abspath(__file__))


def _run_chained():
    seen = set()
    for idx, entry in enumerate(sys.path):
        try:
            abs_dir = os.path.abspath(entry or ".")
            if abs_dir == _here or abs_dir in seen:
                continue
            seen.add(abs_dir)
            candidate = os.path.join(abs_dir, "sitecustomize.py")
            if os.path.isfile(candidate):
                spec = importlib.util.spec_from_file_location(f"_chained_sitecustomize_{idx}", candidate)
                if spec and spec.loader:
                    module = importlib.util.module_from_spec(spec)
                    spec.loader.exec_module(module)
        except Exception:
            continue


try:
    _run_chained()
except Exception:
    pass

try:
    sys.path.insert(0, _here)
    import _tokprof_hook

    _tokprof_hook.install()
except Exception:
    pass
finally:
    try:
        sys.path.remove(_here)
    except ValueError:
        pass
