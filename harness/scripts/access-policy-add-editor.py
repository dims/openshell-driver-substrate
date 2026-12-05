# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Print the AccessPolicy of a JSON file with one more member in its editor binding.

usage: access-policy-add-editor.py <policy.json> <member>
"""
import json
import sys

policy, member = json.load(open(sys.argv[1])), sys.argv[2]
bindings = policy.setdefault("bindings", [])
editor = next((b for b in bindings if b.get("role") == "editor"), None)
if editor is None:
    editor = {"role": "editor", "members": []}
    bindings.append(editor)
if member not in editor.setdefault("members", []):
    editor["members"].append(member)
json.dump(policy, sys.stdout)
