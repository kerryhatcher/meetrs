#!/usr/bin/env bash
# Harden the dist-generated release workflow. Run after `dist generate`:
#   - pin every action to a full commit SHA (update these with the other workflows)
#   - top-level permissions read-only; jobs that write already ask for it
#   - no `secrets: inherit` (the SBOM job needs no secrets)
#   - the tag name reaches the plan step through env, not template expansion
#   - custom jobs use `./` rather than `$/` (same meaning; bessemer's pin check
#     does not recognize `$/` as a local workflow)
set -euo pipefail
f=.github/workflows/release.yml
python3 - "$f" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read()
def sub(old, new):
    global s
    if old not in s:
        sys.exit(f"dist-fixup: pattern not found: {old!r}")
    s = s.replace(old, new)
for old, new in [
    ("actions/checkout@v6\n", "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n"),
    ("actions/upload-artifact@v7\n", "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2\n"),
    ("actions/download-artifact@v8\n", "actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8.0.2\n"),
    ("actions/attest@v4\n", "actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v4.2.2\n"),
]:
    sub(old, new)
s = s.replace("uses: $/.github/workflows/", "uses: ./.github/workflows/")
sub('permissions:\n  "contents": "write"\n', 'permissions:\n  "contents": "read"\n')
sub("    secrets: inherit\n", "")
sub(
    "      - id: plan\n        run: |\n          dist ${{ (!github.event.pull_request && format('host --steps=create --tag={0}', github.ref_name)) || 'plan' }} --output-format=json > plan-dist-manifest.json\n",
    "      - id: plan\n        env:\n          IS_PR: ${{ github.event.pull_request && 'true' || 'false' }}\n          TAG: ${{ github.ref_name }}\n        run: |\n          if [ \"$IS_PR\" = true ]; then args=(plan); else args=(host --steps=create \"--tag=$TAG\"); fi\n          dist \"${args[@]}\" --output-format=json > plan-dist-manifest.json\n",
)
open(p, "w").write(s)
PY
if grep -nE 'uses: [^ ]+@v[0-9]+$' "$f"; then
  echo "dist-fixup: unpinned action left in $f" >&2
  exit 1
fi
