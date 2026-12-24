#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: tested-builds.sh <tag> <folder>

Fetches the Mac and Windows files that the pull request of this tag has built and tested already, and prints the number of that run.
It only reads from GitHub. It needs gh, GH_TOKEN and GH_REPO.

Exit 0: all files are in the folder. Exit 3: there are none for exactly the files of this tag, so they have to be built.
EOF
}

[[ $# -eq 2 ]] || { usage >&2; exit 2; }
TAG="$1"
DIR="$2"
WORKFLOW="release-desktop.yml"
FILES=(tapekeep-aarch64-apple-darwin.tar.gz tapekeep-x86_64-apple-darwin.tar.gz tapekeep-x86_64-pc-windows-msvc.zip)

none() {
  echo "No tested builds to use: $*" >&2
  exit 3
}

[[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || none "$TAG is not a version"

IFS=$'\t' read -r tree parents < <(gh api "repos/$GH_REPO/commits/$TAG" --jq '[.commit.tree.sha, ([.parents[].sha] | join(" "))] | @tsv') ||
  none "GitHub does not know $TAG"

version="$(gh api "repos/$GH_REPO/contents/Cargo.toml?ref=$TAG" -H "Accept: application/vnd.github.raw" | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)"
[[ "v$version" == "$TAG" ]] || none "Cargo.toml says ${version:-nothing}, the tag says $TAG"

# why: the tag is on the merge, and the pull request was built from the commit that went into it. Equal trees mean equal files
built=""
for parent in $parents; do
  [[ "$(gh api "repos/$GH_REPO/commits/$parent" --jq .commit.tree.sha)" == "$tree" ]] && built="$parent"
done
[[ -n "$built" ]] || none "main has other files than the pull request had"

run="$(GH_WANT="$built" gh api "repos/$GH_REPO/actions/workflows/$WORKFLOW/runs?head_sha=$built&event=workflow_dispatch&status=success&per_page=50" --jq '
  [.workflow_runs[] | select(.head_sha == env.GH_WANT and .head_repository.full_name == env.GH_REPO
    and .path == ".github/workflows/release-desktop.yml" and .conclusion == "success")] | max_by(.id) | .id // empty')"
[[ "$run" =~ ^[0-9]+$ ]] || none "no green run on ${built:0:12}"

mkdir -p "$DIR"
for file in "${FILES[@]}"; do
  gh run download "$run" -R "$GH_REPO" --name "$file" --dir "$DIR" >&2 && [[ -s "$DIR/$file" ]] || none "run $run has no $file any more"
done
echo "$run"
