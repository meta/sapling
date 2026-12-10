
A SLAPI client built from a repo name alone, as the megarepo lookups build one for
another repo, uses the server `paths.default` names when `edenapi.url` is empty.

  $ newclientrepo
  $ setconfig paths.default=mononoke://example.com/repo edenapi.url=

  $ sl debugshell -c "print(bindings.edenapi.client(ui._rcfg, reponame='other').diagnostic_repo_url())"
  https://example.com/slapi/other/

  $ sl debugshell -c "print(bindings.edenapi.client(ui._rcfg).diagnostic_repo_url())"
  https://example.com/slapi/repo/

An explicit path names the server, and the repo when no repo name is given.

  $ sl debugshell -c "print(bindings.edenapi.client(ui._rcfg, path='mononoke://other.example.com/third').diagnostic_repo_url())"
  https://other.example.com/slapi/third/

An explicit repo name wins over the repo name in an explicit path.

  $ sl debugshell -c "print(bindings.edenapi.client(ui._rcfg, reponame='other', path='mononoke://other.example.com/third').diagnostic_repo_url())"
  https://other.example.com/slapi/other/

A path that does not parse names no server, so the client does not fall back to the one
`paths.default` names.

  $ sl debugshell -c "
  > try:
  >     print(bindings.edenapi.client(ui._rcfg, path='mononoke://a%20b/repo').diagnostic_repo_url())
  > except Exception as e:
  >     print(e)
  > "
  invalid config item: 'edenapi.url' (relative URL without a base)
