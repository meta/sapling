# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

from bindings import revisionstore

from . import shallowutil


class mutablebasestore:
    def __init__(self):
        self._store = None

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_value, traceback):
        if exc_type is None:
            self._store.flush()
        self._store = None

    def __getattr__(self, name):
        return getattr(self._store, name)


class mutabledatastore(mutablebasestore):
    @staticmethod
    def makestore(repo, path):
        shallowutil.mkstickygroupdir(repo.ui, path)
        return revisionstore.mutabledeltastore(path)

    def __init__(self, repo, path):
        super(mutabledatastore, self).__init__()

        self._store = self.makestore(repo, path)


class mutablehistorystore(mutablebasestore):
    @staticmethod
    def makestore(repo, path):
        shallowutil.mkstickygroupdir(repo.ui, path)
        return revisionstore.mutablehistorystore(path)

    def __init__(self, repo, path):
        super(mutablehistorystore, self).__init__()
        self._store = self.makestore(repo, path)
