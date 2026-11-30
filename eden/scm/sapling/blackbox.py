# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

from bindings import blackbox as _blackbox

events = _blackbox.events


def init(*args, **opts):
    _blackbox.init(*args, **opts)


def log(*args, **opts):
    _blackbox.log(*args, **opts)


sessions = _blackbox.sessions
sync = _blackbox.sync


def shortlist(listlike, count=None, limit=4):
    """Return a value that can be converted to Rust blackbox::event::ShortList"""
    shortlist = []
    for name in listlike:
        shortlist.append(name)
        if len(shortlist) > limit:
            break
    if count is None:
        count = len(listlike)
    return {"short_list": shortlist, "len": count}
