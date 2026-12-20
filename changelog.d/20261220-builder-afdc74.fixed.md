- Dispatch: restore the lane service-manager guard PATH prefix after zsh and
  noninteractive bash startup, including login shells, while chaining user
  startup files. Noninteractive `sh -lc` remains a documented gap.
