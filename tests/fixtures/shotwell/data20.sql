-- Synthetic Shotwell 0.30 library for shotwell-import tests. Load after schema20.sql.
-- Library root: /srv/photos. Every value is invented; the encodings are the ones Shotwell
-- 0.30.14 writes (see the comments). Expected decoding: crates/shotwell-import/tests/.

INSERT INTO VersionTable (id, schema_version, app_version, user_data) VALUES (1, 20, '0.30.14', NULL);

-- Backing photos: 1 editable copy, 2-4 RAW developments (camera JPEG, embedded preview
-- outside the library root, Shotwell's own development), 5 referenced by nobody.
INSERT INTO BackingPhotoTable (id, filepath, timestamp, filesize, width, height, original_orientation, file_format, time_created) VALUES
 (1, '/srv/photos/2019/07/14/IMG_0002_modified.jpg', 1563200000, 2400000, 4000, 3000, 1, 0, 1563200001),
 (2, '/srv/photos/2020/01/05/DSC_1000.JPG', 1578200000, 5100000, 6000, 4000, 1, 0, 1578300000),
 (3, '/var/lib/shotwell-dev/DSC_1000_embedded.jpg', 1578300100, 900000, 1620, 1080, 1, 0, 1578300100),
 (4, '/srv/photos/2020/01/05/DSC_1000_shotwell.jpg', 1578300200, 4800000, 6000, 4000, NULL, 0, 1578300200),
 (5, '/srv/photos/orphan_modified.jpg', 1578300300, 100, 10, 10, 9, 0, 0);

-- Events. 1: photo primary; 2: empty name, NULL source id, legacy primary_photo_id;
-- 3: video primary; 4: dangling primary; 5: garbage source id; 6: no media at all.
INSERT INTO EventTable (id, name, primary_photo_id, time_created, primary_source_id, comment) VALUES
 (1, 'Отпуск в Москве', -1, 1563300000, 'thumb0000000000000001', 'Лето 2019'),
 (2, '', 3, 1578400000, NULL, NULL),
 (3, 'Video party', -1, 1578500000, 'video-0000000000000001', NULL),
 (4, 'Dangling primary', -1, 1578600000, 'thumb00000000000003e7', NULL),
 (5, 'Garbage primary', -1, 1578700000, 'garbage', NULL),
 (6, NULL, -1, 0, NULL, NULL);

-- Photos.
-- 1: plain JPEG, Cyrillic title/comment, event 1, tagged /Места/Москва and /Люди/Аня.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, thumbnail_md5, exif_md5, time_created, flags, rating, file_format, title, backlinks, time_reimported, editable_id, metadata_dirty, developer, develop_shotwell_id, develop_camera_id, develop_embedded_id, comment) VALUES
 (1, '/srv/photos/2019/07/14/IMG_0001.jpg', 4000, 3000, 2345678, 1563100500, 1563090000, 1, 1, 1563100000, 1, NULL, 'd41d8cd98f00b204e9800998ecf8427e', 'aa11', 'bb11', 1563100001, 0, 3, 0, 'Красная площадь', NULL, NULL, -1, 0, 'CAMERA', -1, -1, -1, 'Вечер');

-- 2: edited JPEG: externally edited copy (editable_id 1), all four transformation groups
-- with legacy locale-comma numbers, user-rotated (orientation 6 over original 1), flagged.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, thumbnail_md5, exif_md5, time_created, flags, rating, file_format, title, backlinks, time_reimported, editable_id, metadata_dirty, developer, develop_shotwell_id, develop_camera_id, develop_embedded_id, comment) VALUES
 (2, '/srv/photos/2019/07/14/IMG_0002.jpg', 4000, 3000, 2400000, 1563100600, 1563090100, 6, 1, 1563100000, 1,
'[adjustments]
contrast=0
exposure=0,5
expansion={ 0, 225 }
highlights=-4,32258
saturation=1.5
shadows=4,77419
temperature=0
tint=-2

[crop]
bottom=2385
left=0
right=3196
top=191

[redeye]
num_points=2
center0=(1735, 1201)
radius0=12
center1=(1890, 1188)
radius1=11

[straighten]
angle=2.25
', 'md5-2', 'aa22', 'bb22', 1563100002, 16, 5, 0, NULL, NULL, 1563250000, 1, 1, 'CAMERA', -1, -1, -1, NULL);

-- 3: RAW (NEF) with three developments; developer CAMERA; legacy primary of event 2.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, thumbnail_md5, exif_md5, time_created, flags, rating, file_format, title, backlinks, time_reimported, editable_id, metadata_dirty, developer, develop_shotwell_id, develop_camera_id, develop_embedded_id, comment) VALUES
 (3, '/srv/photos/2020/01/05/DSC_1000.NEF', 6016, 4016, 25000000, 1578200000, 1578190000, 1, 1, 1578200100, 2, NULL, 'md5-3', NULL, NULL, 1578200101, 0, 4, 1, NULL, NULL, NULL, -1, 0, 'CAMERA', 4, 2, 3, NULL);

-- 4: RAW (RW2) with a Cyrillic name, developer SHOTWELL but no development rows yet,
-- orientation 8, two faces, three-level tag /Люди/Аня/Детство.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, thumbnail_md5, exif_md5, time_created, flags, rating, file_format, title, backlinks, time_reimported, editable_id, metadata_dirty, developer, develop_shotwell_id, develop_camera_id, develop_embedded_id, comment) VALUES
 (4, '/srv/photos/2020/01/05/Ёлка.RW2', 5184, 3888, 21000000, 1578200500, 1578191000, 8, 8, 1578200100, 2, NULL, 'md5-4', NULL, NULL, 1578200102, 0, 0, 1, NULL, NULL, NULL, -1, 0, 'SHOTWELL', -1, -1, -1, NULL);

-- 5: legacy hidden flag (0x1) -> Shotwell shows rating -1. 6: legacy favourite (0x2) -> 5.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, time_created, flags, rating, file_format, developer, comment) VALUES
 (5, '/srv/photos/2018/03/01/hidden.jpg', 100, 100, 1000, 1519900000, 1519890000, 1, 1, 1519900100, -1, NULL, 'md5-5', 1519900101, 1, 2, 0, 'CAMERA', NULL),
 (6, '/srv/photos/2018/03/01/favourite.jpg', 100, 100, 1000, 1519900000, 1519890001, 1, 1, 1519900100, -1, NULL, 'md5-6', 1519900102, 2, 0, 0, 'CAMERA', NULL);

-- 7: trashed (0x4): Shotwell detached it from tag 3 and event 1 into backlinks.
-- 8: offline (0x8) PNG. 9-11: TIFF, BMP, GIF.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, time_created, flags, rating, file_format, backlinks, developer) VALUES
 (7, '/srv/photos/2019/07/14/IMG_0007.jpg', 100, 100, 1000, 1563100700, 1563090700, 1, 1, 1563100000, -1, NULL, 'md5-7', 1563100007, 4, 0, 0, 'tag=3|
event=1|
', 'CAMERA'),
 (8, '/srv/photos/2019/07/14/screenshot.png', 1920, 1080, 300000, 1563100800, 0, 1, 1, 1563100000, 1, NULL, 'md5-8', 1563100008, 8, 0, 2, NULL, 'CAMERA'),
 (9, '/srv/photos/scans/scan.tif', 2000, 3000, 18000000, 1500000000, 0, 1, 1, 1500000100, -1, NULL, 'md5-9', 1500000101, 0, 0, 3, NULL, 'CAMERA'),
 (10, '/srv/photos/scans/old.bmp', 640, 480, 921654, 1500000000, 0, 1, 1, 1500000100, -1, NULL, 'md5-10', 1500000102, 0, 0, 4, NULL, 'CAMERA'),
 (11, '/srv/photos/scans/anim.gif', 320, 240, 50000, 1500000000, 0, 1, 1, 1500000100, -1, NULL, 'md5-11', 1500000103, 0, 0, 5, NULL, 'CAMERA');

-- 12: decodable-with-warnings row: unknown file format 7, rating 9 (clamped), orientation
-- 0 (reset to 1), unknown flag bit 0x100, NULL developer, stale backlinks on a live photo.
-- 13: dangling event, dangling editable copy, file outside the library root.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, time_created, flags, rating, file_format, backlinks, editable_id, developer) VALUES
 (12, '/srv/photos/misc/weird.heic', 10, 10, 10, 1600000000, 1600000000, 0, 1, 0, -1, NULL, 'md5-12', 1600000001, 256, 9, 7, 'tag=1|', -1, NULL),
 (13, '/mnt/elsewhere/outside.jpg', 10, 10, 10, 1600000000, 1600000000, 1, 1, 1600000000, 999, NULL, 'md5-13', 1600000002, 0, 0, 0, NULL, 77, 'BOGUS');

-- 14: file name that is not valid UTF-8 (byte 0xFF), stored as TEXT like g_file_get_path.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, time_created, flags, rating, file_format, developer) VALUES
 (14, CAST(X'2F7372762F70686F746F732F6D6973632F6261642DFF2E6A7067' AS TEXT), 10, 10, 10, 1600000000, 0, 1, 1, 1600000000, -1, NULL, 'md5-14', 1600000003, 0, 0, 0, 'CAMERA');

-- 15: transformations that are not a key file (Shotwell would abort on load).
-- 16: crop with a -1 side (ignored by Shotwell) and an unknown group kept verbatim.
INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, time_created, flags, rating, file_format, developer) VALUES
 (15, '/srv/photos/misc/broken-edits.jpg', 10, 10, 10, 1600000000, 0, 1, 1, 1600000000, -1, 'this is not a key file', 'md5-15', 1600000004, 0, 0, 0, 'CAMERA'),
 (16, '/srv/photos/misc/odd-edits.jpg', 10, 10, 10, 1600000000, 0, 1, 1, 1600000000, -1, '[crop]
left=-1
top=0
right=10
bottom=10

[future]
foo=bar
', 'md5-16', 1600000005, 0, 0, 0, 'CAMERA');

-- Videos. 1: event 1 member and event 3 primary. 2: trashed (0x1) with backlinks.
-- 3: flagged + offline (0x6) MTS. 4: AVI GStreamer cannot interpret, rejected (-1).
INSERT INTO VideoTable (id, filename, width, height, clip_duration, is_interpretable, filesize, timestamp, exposure_time, import_id, event_id, md5, time_created, rating, title, backlinks, time_reimported, flags, comment) VALUES
 (1, '/srv/photos/2019/07/14/VID_0001.mp4', 1920, 1080, 33.4, 1, 80000000, 1563100900, 1563090900, 1563100000, 1, 'vmd5-1', 1563100009, 2, 'Салют', NULL, NULL, 0, 'с балкона'),
 (2, '/srv/photos/2019/07/14/VID_0002.mov', 1920, 1080, 5.0, 1, 9000000, 1563101000, 1563091000, 1563100000, -1, 'vmd5-2', 1563100010, 0, NULL, 'tag=5|
', NULL, 1, NULL),
 (3, '/srv/photos/2020/01/05/00001.MTS', 1920, 1080, 61.0, 1, 120000000, 1578201000, 1578191100, 1578200100, 2, 'vmd5-3', 1578200103, 0, NULL, NULL, NULL, 6, NULL),
 (4, '/srv/photos/2005/clip.avi', 640, 480, 12.5, 0, 4000000, 1110000000, 0, 1110000100, -1, 'vmd5-4', 1110000101, -1, NULL, NULL, NULL, 0, NULL);

-- Tags. Hierarchical paths, a flat tag, a NULL list, legacy numeric ids, a missing parent,
-- the A + /A pair Shotwell merges, bad tokens, and a name Shotwell would delete.
INSERT INTO TagTable (id, name, photo_id_list, time_created) VALUES
 (1, '/Места', 'thumb0000000000000001,thumb0000000000000003,video-0000000000000001,', 1563300001),
 (2, '/Места/Москва', 'thumb0000000000000001,video-0000000000000001,', 1563300002),
 (3, '/Люди', 'thumb0000000000000001,thumb0000000000000004,', 1563300003),
 (4, '/Люди/Аня', 'thumb0000000000000001,thumb0000000000000004,', 1563300004),
 (5, 'Summer', 'thumb0000000000000002,thumb0000000000000003,', 1563300005),
 (6, 'Empty', NULL, 1563300006),
 (7, '/Люди/Аня/Детство', 'thumb0000000000000004,', 1563300007),
 (8, 'Legacy', '1,2,', 1300000000),
 (9, '/Orphan/Child', 'thumb0000000000000002,', 1563300009),
 (10, 'Dup', 'thumb0000000000000002,', 1563300010),
 (11, '/Dup', 'thumb0000000000000003,', 1563300011),
 (12, 'Bad', 'thumb0000000000000001,thumbXYZ,thumb00000000000003e7,event-0000000000000001, thumb0000000000000002,', 1563300012),
 (13, '   ', 'thumb0000000000000001,', 1563300013),
 (14, '  Padded ', 'thumb000000000000000b,', 1563300014);

-- Faces (ENABLE_FACES build). Geometry: Rectangle;cx;cy;half_w;half_h in raw fractions.
INSERT INTO FaceTable (id, name, time_created) VALUES
 (1, 'Аня', 1578300000),
 (2, 'Борис', 1578300001),
 (3, 'Unused', 1578300002);
INSERT INTO FaceLocationTable (id, face_id, photo_id, geometry) VALUES
 (1, 1, 4, 'Rectangle;0.25;0.40000000000000002;0.050000000000000003;0.080000000000000002'),
 (2, 2, 4, 'Rectangle;0.69999999999999996;0.29999999999999999;0.059999999999999998;0.089999999999999997'),
 (3, 1, 1, 'Rectangle;0.5;0.5;0.10000000000000001;0.10000000000000001'),
 (4, 1, 999, 'Rectangle;0.5;0.5;0.1;0.1'),
 (5, 42, 1, 'Rectangle;0.5;0.5;0.1;0.1'),
 (6, 2, 2, 'Circle;0.5;0.5;0.1'),
 (7, 2, 3, 'Rectangle;0,5;0.5;0.1;0.1');

-- Saved searches: every criteria table and every enum value at least once.
INSERT INTO SavedSearchDBTable (id, name, operator) VALUES
 (1, 'Все условия', 'ALL'),
 (2, 'Any rating', 'ANY'),
 (3, 'Not flagged', 'NONE'),
 (4, 'Broken operator', 'SOME');
INSERT INTO SavedSearchDBTable_Text (id, search_id, search_type, context, text) VALUES
 (1, 1, 'TITLE', 'CONTAINS', 'море'),
 (2, 1, 'TAG', 'IS_EXACTLY', 'Аня'),
 (3, 1, 'FACE', 'IS_SET', NULL),
 (4, 1, 'COMMENT', 'DOES_NOT_CONTAIN', 'draft'),
 (5, 1, 'ANY_TEXT', 'IS_NOT_SET', NULL),
 (6, 1, 'EVENT_NAME', 'STARTS_WITH', 'Отпуск'),
 (7, 1, 'FILE_NAME', 'ENDS_WITH', '.NEF'),
 (8, 99, 'TITLE', 'CONTAINS', 'dangling search'),
 (9, 2, 'TITLE', 'FUZZY', 'unknown context'),
 (10, 2, 'RATING', 'CONTAINS', 'type mismatch');
INSERT INTO SavedSearchDBTable_MediaType (id, search_id, search_type, context, type) VALUES
 (1, 1, 'MEDIA_TYPE', 'IS', 'PHOTO_RAW'),
 (2, 1, 'MEDIA_TYPE', 'IS_NOT', 'VIDEO'),
 (3, 2, 'MEDIA_TYPE', 'IS', 'PHOTO_ALL');
INSERT INTO SavedSearchDBTable_Flagged (id, search_id, search_type, flag_state) VALUES
 (1, 1, 'FLAG_STATE', 'FLAGGED'),
 (2, 3, 'FLAG_STATE', 'UNFLAGGED');
INSERT INTO SavedSearchDBTable_Modified (id, search_id, search_type, context, modified_state) VALUES
 (1, 1, 'MODIFIED_STATE', 'HAS', 'INTERNAL_CHANGES'),
 (2, 1, 'MODIFIED_STATE', 'HAS_NO', 'EXTERNAL_CHANGES'),
 (3, 2, 'MODIFIED_STATE', 'HAS', 'MODIFIED');
INSERT INTO SavedSearchDBTable_Rating (id, search_id, search_type, rating, context) VALUES
 (1, 1, 'RATING', 3, 'AND_HIGHER'),
 (2, 2, 'RATING', -1, 'ONLY'),
 (3, 2, 'RATING', 2, 'AND_LOWER');
INSERT INTO SavedSearchDBTable_Date (id, search_id, search_type, context, date_one, date_two) VALUES
 (1, 1, 'DATE', 'BETWEEN', 1546300800, 1577836800),
 (2, 2, 'DATE', 'EXACT', 1563062400, 1563062400),
 (3, 2, 'DATE', 'AFTER', 1563062400, 0),
 (4, 2, 'DATE', 'BEFORE', 1563062400, 0),
 (5, 2, 'DATE', 'IS_NOT_SET', 0, 0);

-- Tombstones: removed by the user, auto-detected duplicate, unknown reason.
INSERT INTO TombstoneTable (id, filepath, filesize, md5, time_created, reason) VALUES
 (1, '/srv/photos/2018/removed.jpg', 12345, 'md5-removed', 1550000000, 0),
 (2, '/srv/photos/2018/dupe.jpg', 12345, 'md5-dupe', 1550000001, 1),
 (3, '/srv/photos/2018/odd.jpg', NULL, NULL, 1550000002, 7);
