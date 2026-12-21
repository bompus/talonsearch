"""Zero-dependency Python client for TalonSearch (HTTP/UDS + ctypes native FFI)."""

from .http import TalonHttpClient, TalonHttpError
from .native import TalonNativeIndex

__all__ = ["TalonHttpClient", "TalonHttpError", "TalonNativeIndex"]
