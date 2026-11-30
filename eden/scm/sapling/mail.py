# Portions Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# mail.py - email header helpers
#
# Copyright 2006 Olivia Mackall <olivia@selenic.com>
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2 or any later version.


import email.header


def headdecode(s):
    """Decodes RFC-2047 header"""
    uparts = []
    for part, charset in email.header.decode_header(s):
        if isinstance(part, type("")):
            uparts.append(part)
            continue
        if charset is not None:
            try:
                uparts.append(part.decode(charset))
                continue
            except UnicodeDecodeError:
                pass
        try:
            uparts.append(part.decode("utf-8"))
            continue
        except UnicodeDecodeError:
            pass
        uparts.append(part.decode("ISO-8859-1"))
    return " ".join(uparts)
