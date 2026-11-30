-- Namespace `library`, version 2.
--
-- `media.content_id`: the Apple content identifier a Live Photo's still shares with its
-- movie (gallery_media::Metadata::content_id), recorded when a file is imported. A
-- movie found in the library tree, imported with `gallery import` or uploaded from the
-- browser that carries the identifier of a photo without a movie becomes that photo's
-- `live_movie` file instead of an item of its own.
ALTER TABLE media ADD COLUMN content_id TEXT
    CHECK (content_id IS NULL OR (length(content_id) BETWEEN 1 AND 64));

CREATE INDEX media_content_id ON media (content_id) WHERE content_id IS NOT NULL;
