-- Task PR metadata, indexed separately from card JSON.
CREATE TABLE item_pull_requests (
    item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    repo TEXT NOT NULL,
    number INTEGER NOT NULL CHECK(number BETWEEN 1 AND 2147483647),
    PRIMARY KEY(item, owner, repo, number)
) WITHOUT ROWID;
CREATE INDEX item_pull_requests_ref ON item_pull_requests(owner, repo, number);
CREATE INDEX item_pull_requests_repo ON item_pull_requests(owner, repo);
