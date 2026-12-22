- Codex and Grok trust updates preserve symlink target modes and leave their
  parent directory permissions unchanged. Non-regular or foreign-owned
  symlink targets are refused before reading or locking, and Grok holds both
  the seat and canonical target locks.
