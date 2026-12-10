# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for the gitimport tests: a local deployment, and `sql QUERY`,
which prints the rows of a query on its metadata database as the `sqlite3`
shell does.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)

    @command
    def sql(args):
        import sqlite3
        db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
        with db:
            rows = db.execute(args[0]).fetchall()
        def text(value):
            if value is None:
                return ""
            if isinstance(value, bytes):
                return value.decode(errors="replace")
            return str(value)
        return "".join("|".join(map(text, row)) + "\n" for row in rows)
