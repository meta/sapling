#require git no-eden no-windows

  $ eagerepo
  $ enable github
  $ export SL_TEST_GH_URL=https://github.com/meta/test_github_repo.git
  $ . $TESTDIR/git.sh
  $ configure github.pr-workflow=overlap
  $ setconfig github.pull-request-review-url-template='https://review.example.com/{owner}/{repo}/{number}'
  $ setconfig github.pull-request-review-tool-name=MyReview

build up a github repo

  $ sl init --git repo1
  $ cd repo1
  $ echo a > a1
  $ sl ci -Aqm one
  $ echo a >> a1
  $ sl ci -Aqm two

confirm it is a 'github_repo'
  $ sl log -r. -T '{github_repo}\n'
  True

test sending pr with a customized review link: the mock server expects the
footer to link to the configured review tool, so this only passes if the
templates were applied

  $ sl pr submit --config extensions.pr_submit=$TESTDIR/github/mock_create_prs_footer.py
  pushing 2 to https://github.com/meta/test_github_repo.git
  created new pull request: https://github.com/meta/test_github_repo/pull/42
  created new pull request: https://github.com/meta/test_github_repo/pull/43
  updated body for https://github.com/meta/test_github_repo/pull/43
  updated body for https://github.com/meta/test_github_repo/pull/42
