The Python version age uses `bindings.version.DATE_INT` rather than splitting `VERSION`.

  >>> from datetime import datetime
  >>> from unittest.mock import patch
  >>> from sapling import util
  >>> with patch.object(util.datetime, "datetime", wraps=datetime) as clock:
  ...     clock.now.return_value = datetime(2025, 2, 1)
  ...     for version, date in [
  ...         ("20250101_001945_abc", 20250101),
  ...         ("dev", 0),
  ...         ("invalid", 20250230),
  ...     ]:
  ...         with (
  ...             patch.object(util.bindings.version, "VERSION", version),
  ...             patch.object(util.bindings.version, "DATE_INT", date),
  ...         ):
  ...             print(version, util.versionagedays())
  20250101_001945_abc 31
  dev 0
  invalid 0
