# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Unit tests of the Kleinia Workloads window.

The tests import the package the way the application does, from
``gui/src``, so they exercise the same module objects the installed
launcher loads. `unittest discover -s gui/tests -t .` from the repository
root finds them; nothing here needs a display.
"""

import os
import sys

_SRC = os.path.abspath(os.path.join(os.path.dirname(__file__), os.pardir, "src"))
if _SRC not in sys.path:
    sys.path.insert(0, _SRC)
