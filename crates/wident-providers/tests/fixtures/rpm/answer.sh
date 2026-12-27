#!/bin/sh
# Answers like rpm 6.0.2 does when it is asked for the package that owns
# each path, with the options and the query format the lookup passes.
#
# The body replays what the real program writes, in the order of the paths
# asked: a package name for an owned path on standard output, the sentence
# "file <path> is not owned by any package" on standard output for a path
# that exists and belongs to no package, and "error: file <path>: No such
# file or directory" on standard error for a path that does not exist. The
# exit code is the number of paths that were not answered with a package
# name.
while [ "$1" != -- ] && [ -n "$1" ]; do shift; done
shift
status=0
for p in "$@"; do
  case "$p" in
    */org.example.unowned)
      printf 'file %s is not owned by any package\n' "$p"
      status=$((status + 1)) ;;
    */org.example.missing)
      printf 'error: file %s: No such file or directory\n' "$p" >&2
      status=$((status + 1)) ;;
    *) printf 'pkg-%s\n' "$(basename "$p")" ;;
  esac
done
exit $status
