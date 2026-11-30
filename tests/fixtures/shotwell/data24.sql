-- Small schema-24 (Shotwell 0.32-shaped) library. Load after schema24.sql.
-- Unset timestamps are NULL instead of 0; GPS, face embedding and guess columns are set.

INSERT INTO VersionTable (id, schema_version, app_version, user_data) VALUES (1, 24, '0.32.1', NULL);

INSERT INTO EventTable (id, name, primary_photo_id, time_created, primary_source_id, comment) VALUES
 (1, 'Прогулка', NULL, NULL, 'thumb0000000000000001', NULL);

INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, transformations, md5, thumbnail_md5, exif_md5, time_created, flags, rating, file_format, title, backlinks, time_reimported, editable_id, metadata_dirty, developer, develop_shotwell_id, develop_camera_id, develop_embedded_id, comment, has_gps, gps_lat, gps_lon) VALUES
 (1, '/srv/photos/2024/05/01/IMG_1.jpg', 4032, 3024, 3000000, 1714550000, 1714540000, 6, 6, 1714550100, 1, NULL, 'm1', NULL, NULL, 1714550101, 0, 4, 0, NULL, NULL, NULL, -1, 0, 'CAMERA', -1, -1, -1, NULL, 1, 55.7539, 37.6208),
 (2, '/srv/photos/2024/05/01/IMG_2.jpg', 4032, 3024, 3000000, NULL, NULL, 1, 1, 1714550100, 1, '[straighten]
angle=-1.5
', 'm2', NULL, NULL, NULL, 0, 0, 0, NULL, NULL, NULL, -1, 0, 'CAMERA', -1, -1, -1, NULL, -1, NULL, NULL);

INSERT INTO VideoTable (id, filename, width, height, clip_duration, is_interpretable, filesize, timestamp, exposure_time, import_id, event_id, md5, time_created, rating, title, backlinks, time_reimported, flags, comment) VALUES
 (1, '/srv/photos/2024/05/01/VID_1.mp4', 1920, 1080, 3.5, 1, 1000000, NULL, NULL, NULL, 1, 'vm1', NULL, 0, NULL, NULL, NULL, 0, NULL);

INSERT INTO TagTable (id, name, photo_id_list, time_created) VALUES
 (1, '/Город', 'thumb0000000000000001,thumb0000000000000002,', NULL),
 (2, '/Город/Парк', 'thumb0000000000000001,', NULL);

INSERT INTO FaceTable (id, name, time_created, ref) VALUES
 (1, 'Вера', NULL, 1);
INSERT INTO FaceLocationTable (id, face_id, photo_id, geometry, vec, guess) VALUES
 (1, 1, 1, 'Rectangle;0.3;0.6;0.05;0.125', '0.1,-0.2,0.3', 0),
 (2, 1, 2, 'Rectangle;0.5;0.5;0.1;0.1', NULL, 1);

INSERT INTO TombstoneTable (id, filepath, filesize, md5, time_created, reason) VALUES
 (1, '/srv/photos/2024/old.jpg', 1, 'mt', NULL, 0);
