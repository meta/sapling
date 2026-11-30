# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# fileserverclient.py - client for communicating with the cache process


import traceback

from sapling import error, perftrace, wireproto

from . import constants, shallowutil

# Statistics for debugging
fetchcost = 0
fetches = 0
fetched = 0
fetchmisses = 0


def peersetup(ui, peer):
    class remotefilepeer(peer.__class__):
        @wireproto.batchable
        def getfile(self, file, node):
            if not self.capable("getfile"):
                raise error.Abort(
                    "configured remotefile server does not support getfile"
                )
            f = wireproto.future()
            yield {"file": file, "node": node}, f
            code, data = f.value.split("\0", 1)
            if int(code):
                raise error.LookupError(file, node, data)
            yield data

        @wireproto.batchable
        def getflogheads(self, path):
            if not self.capable("getflogheads"):
                raise error.Abort(
                    "configured remotefile server does not support getflogheads"
                )
            f = wireproto.future()
            yield {"path": path}, f
            heads = f.value.decode().split("\n") if f.value else []
            yield heads

        def _updatecallstreamopts(self, command, opts):
            if command != "getbundle":
                return
            if "remotefilelog" not in shallowutil.peercapabilities(self):
                return
            if not hasattr(self, "_localrepo"):
                return
            if constants.REQUIREMENT not in self._localrepo.requirements:
                return

            bundlecaps = opts.get("bundlecaps")
            if bundlecaps:
                bundlecaps = [bundlecaps]
            else:
                bundlecaps = []

            bundlecaps.append("remotefilelog")
            opts["bundlecaps"] = ",".join(bundlecaps)

        def _callstream(self, cmd, **opts):
            self._updatecallstreamopts(cmd, opts)
            return super(remotefilepeer, self)._callstream(cmd, **opts)

    peer.__class__ = remotefilepeer


class fileserverclient:
    """A client for requesting files from the remote file server."""

    def __init__(self, repo):
        ui = repo.ui
        self.repo = repo
        self.ui = ui

    @perftrace.tracefunc("Prefetch Files")
    def prefetch(self, fileids, force=False, fetchdata=True, fetchhistory=True):
        """downloads the given file versions to the cache"""
        repo = self.repo

        contentstore = repo.fileslog.filestore
        metadatastore = repo.fileslog.metadatastore

        if force:
            # There are handful of cases (such as fetching up-to-date linkrev after
            # pushrebase) where we need to force prefetch data that is present in the
            # local store, for this specific case, let's build shared-only stores. See
            # D19412620.
            contentstore = contentstore.getsharedmutable()
            metadatastore = metadatastore.getsharedmutable()

        if type(fileids) is not list:
            fileids = list(fileids)

        if fetchdata:
            contentstore.prefetch(fileids)
        if fetchhistory:
            metadatastore.prefetch(fileids)

    def logstacktrace(self):
        self.ui.log(
            "remotefilelog",
            "excess remotefilelog fetching:\n%s\n",
            "".join(traceback.format_stack()),
        )
