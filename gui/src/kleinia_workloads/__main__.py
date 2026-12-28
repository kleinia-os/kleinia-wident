# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""``python3 -m kleinia_workloads`` — the entry point of the launcher."""

import sys

from .app import main

if __name__ == "__main__":
    sys.exit(main(sys.argv))
