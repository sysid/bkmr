-- Images that bookmark content references as `bkmr-blob:<sha256>`. Content-addressed: the same
-- bytes are stored once, however many notes or saved states refer to them. A blob is kept while
-- any bookmark or any history state contains its sha, and deleted with the last one; that link is
-- the text itself, so there is no foreign key and no reference count to keep in step.
-- created_at gives an image no row references yet (stored with `blob put`, note still to be
-- written) a day before collection deletes it.
CREATE TABLE blobs (
    sha256     TEXT PRIMARY KEY NOT NULL,
    mime       TEXT NOT NULL,
    data       BLOB NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);
