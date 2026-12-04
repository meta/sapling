#inprocess-hg-incompatible

A remote-only command reports the repository selected by -R in command_info.

  $ eagerepo
  $ newserver remote-only
  $ echo payload > file
  $ sl commit -Aqm initial
  $ rev=$(sl log -r . -T '{node}')
  $ cd "$TESTTMP"

A scheme alias from config labels the repository it resolves to.

  $ cat >> "$HGRCPATH" << 'EOF'
  > [schemes]
  > repo-label = test:remote-{1}
  > EOF
  $ SL_LOG=command_info=info sl cat -R repo-label:only -r "$rev" file 2> telemetry
  payload
  $ grep -o 'command_info: version=.*' telemetry
  command_info: version="[^"]*" repo="remote-only" is_linked_worktree=false (re)

The selection also wins over an unrelated checkout and reaches the sampling file.

  $ newserver checkout-upstream
  $ newclientrepo checkout checkout-upstream
  $ unset SCM_SAMPLING_FILEPATH
  $ cat >> "$HGRCPATH" << EOF
  > [sampling]
  > key.command_info=command_info
  > filepath=$TESTTMP/remote-sample
  > [experimental]
  > enable-distributed-tracing=false
  > EOF
  $ sl cat -R test:remote-only -r "$rev" file
  payload
  >>> import json, os
  >>> with open(os.path.join(os.environ['TESTTMP'], 'remote-sample'), 'rb') as f:
  ...     samples = [json.loads(record) for record in f.read().split(b'\0') if record]
  >>> [s['data']['repo'] for s in samples if s['category'] == 'command_info' and 'repo' in s['data']]
  ['remote-only']
