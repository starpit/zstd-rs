#!/usr/bin/env bash
# Builds the site and commits it to the gh-pages branch, for GitHub Pages.
#
#   scripts/publish-site.sh [--push] [BASE [TIP]]     (defaults: master and HEAD)
#
# Without --push the branch is only updated locally, so it can be looked at first.
# SITE_REPO_URL (for example https://github.com/<owner>/zstd-rs) makes commit hashes link to GitHub.
set -euo pipefail

push=false
if [ "${1:-}" = "--push" ]; then
    push=true
    shift
fi
repo=$(git rev-parse --show-toplevel)
remote=${SITE_REMOTE:-origin}

python3 "$repo/scripts/build-site.py" "$@"

worktree=$(mktemp -d)
trap 'git -C "$repo" worktree remove --force "$worktree" >/dev/null 2>&1 || true' EXIT
if git -C "$repo" show-ref --quiet refs/heads/gh-pages; then
    git -C "$repo" worktree add --quiet "$worktree" gh-pages
else
    git -C "$repo" worktree add --quiet --detach "$worktree"
    git -C "$worktree" checkout --quiet --orphan gh-pages
fi
git -C "$worktree" rm -rqf --ignore-unmatch . >/dev/null
cp -R "$repo/site/." "$worktree/"
# Serve the files as they are, without Jekyll
touch "$worktree/.nojekyll"
git -C "$worktree" add -A
if git -C "$worktree" diff --cached --quiet; then
    echo "gh-pages is up to date"
else
    git -C "$worktree" commit --quiet -m "Site for $(git -C "$repo" rev-parse --short HEAD)"
    echo "committed $(git -C "$worktree" rev-parse --short HEAD) to gh-pages"
fi
if $push; then
    git -C "$repo" push "$remote" gh-pages
else
    echo "not pushed; look at it with: git -C \"$repo\" show --stat gh-pages, then run again with --push"
fi
