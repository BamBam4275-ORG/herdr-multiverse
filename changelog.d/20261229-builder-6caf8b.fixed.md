- Backlog: a card that was closed, reopened and asked again needs a new answer,
  even if the question reads the same. The board, `backlog list`, dispatch and
  the local page now agree on this, for answers from `backlog answer` as well.
  `backlog answer` records the same words again for such a card.
- CLI: a question or an option that holds one of the phrases that mark the hub's
  own messages, `HUMAN (verbatim, via hub)` or `ANSWERED ON THE LOCAL PAGE`,
  cannot be answered on the page of `multiverse web`. If such an option was
  recorded before, the answer does not count and `pickers --pass-on` sends
  nothing. Reseed running Nexuses to pick up the sentence that explains this.
- CLI: after a click on the page of `multiverse web`, the card's state no longer
  says that it waits for you while the card stays in its place.
