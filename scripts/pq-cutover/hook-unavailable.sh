#!/bin/bash
# hook-unavailable.sh -- the placeholder upgrade hook for employee-scenario.sh.
# The /36 release has no post-quantum identity and no upgrade tool, so every
# verb refuses. The assembled build replaces this with a real tool that honours
# the contract in README.md ("The hook"). It never touches its arguments' paths.
echo "pq-upgrade hook: UNAVAILABLE on /36 (verb: ${1:-none}); no new identity, no binding, no successor collections" >&2
exit 3
