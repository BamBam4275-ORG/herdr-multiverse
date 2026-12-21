- State: the fleet sweep lock no longer follows a symlink at
  `<state_dir>/sweep.lock`. It now opens through `mv_core::lock`'s opener,
  which refuses a symlink with `O_NOFOLLOW` (`ELOOP`) and fchmods the
  descriptor to 0600, so acquiring the lock can no longer truncate and
  overwrite the file a symlink points to.
