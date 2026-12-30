- The configuration tests that failed on real Windows now use paths that are
  absolute there. A project roster that another program holds open is an error
  on Windows, not a missing roster; the test now says so.
