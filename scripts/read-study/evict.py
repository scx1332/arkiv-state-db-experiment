#!/usr/bin/env python3
"""Drops one file's clean pages from the kernel page cache (not system-wide)."""
import os, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
os.close(fd)
