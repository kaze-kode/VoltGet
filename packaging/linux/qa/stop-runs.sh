#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# In the VM: stop every running test batch (runners, their Python, the test programs). Call it alone:
#   bash ~/vmstop.sh        (never name a runner script in the same ssh command: pkill -f would match that shell)
for pat in 'run-all\.sh' 'rerun-failed\.sh' 'run[0-9]\.sh' 'run-tests\.py' '/t/[a-z0-9-]*/deps/'; do
  for p in $(pgrep -f "$pat"); do [ "$p" != "$$" ] && kill "$p" 2>/dev/null; done
done
sleep 2; pgrep -fa 'rerun-failed\.sh|vmall|run[0-9]\.sh|run-tests\.py|/deps/' | grep -v 'pgrep\|vmstop' | head -5; echo stopped
