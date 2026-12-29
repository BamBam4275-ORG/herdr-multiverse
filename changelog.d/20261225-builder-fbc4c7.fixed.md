- `scripts/check-private-names.sh`: when `MV_PRIVATE_NAMES` is set but the file
  is missing or has no entries, the check now exits 2, so the pre-push hook
  refuses the push. It used to print a notice and pass. An unset variable
  still skips.
