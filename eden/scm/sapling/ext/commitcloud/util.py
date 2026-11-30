# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.


import os

from sapling import encoding, error, util
from sapling.i18n import _

from . import error as ccerror

SERVICE = "commitcloud"


def getuserconfigpath(ui, overrideconfig):
    """returns the path for per-user configuration

    These paths can be overridden using the given config option.

    Unix:
        returns the home dir, based on 'HOME' environment variable
        if it is set and not equal to the empty string
    Windows:
        returns the value of the 'APPDATA' environment variable
        if it is set and not equal to the empty string
    """
    path = ui.config("commitcloud", overrideconfig)
    if path and not os.path.isdir(path):
        raise ccerror.ConfigurationError(
            ui, _("invalid commitcloud.%s '%s'") % (overrideconfig, path)
        )
    if path:
        return util.expandpath(path)

    if util.iswindows:
        envvar = "APPDATA"
    else:
        envvar = "HOME"
    configpath = encoding.environ.get(envvar)
    if not configpath:
        raise ccerror.ConfigurationError(
            ui, _("$%s environment variable not found") % envvar
        )

    if not os.path.isdir(configpath):
        raise ccerror.ConfigurationError(ui, _("invalid config path '%s'") % configpath)

    return configpath


def getreponame(repo):
    """get the configured reponame for this repo"""
    reponame = repo.ui.config("remotefilelog", "reponame")
    if not reponame:
        raise ccerror.ConfigurationError(repo.ui, _("unknown repo"))
    return reponame


def getnullableremotepath(ui):
    """Select an appropriate remote repository to connect to for commit cloud operations."""
    if "default" not in ui.paths:
        return None
    path = ui.paths.getpath("default")
    return path.pushloc or path.loc


def getremotepath(ui):
    path = getnullableremotepath(ui)
    if not path:
        raise error.Abort(
            _("'default' repository isn't configured!"),
            hint=_("see '@prog@ help config.paths'"),
        )
    return path


def is_supported(repo):
    """Whether commit cloud is supported in the repo.
    This function should make a fast local decision without network side effects.
    """
    path = getnullableremotepath(repo.ui)
    if not path:
        return False

    supported_re = repo.config.get.as_regex("commitcloud", "supported-url-regex")
    if supported_re:
        from .. import schemes

        path = schemes.expandscheme(path)
        if not supported_re.match(path):
            return False
    return True


class scratchbranchmatcher:
    def __init__(self, ui):
        scratchbranchpat = ui.config("infinitepush", "branchpattern")
        if scratchbranchpat:
            _, _, matchfn = util.stringmatcher(scratchbranchpat)
        else:
            matchfn = lambda x: False
        self._matchfn = matchfn

    def match(self, bookmark):
        return self._matchfn(bookmark)


def supported(repo):
    """test if a repo support commit cloud"""
    if "git" in repo.storerequirements:
        return False
    if not repo.ui.paths.get("default"):
        return False
    return True
