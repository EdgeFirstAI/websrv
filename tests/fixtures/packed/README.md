# Packed point cloud fixtures

Made-up point clouds and their packed form. For each name, `<name>.cdr` is a `sensor_msgs/msg/PointCloud2` as published, and `<name>.packed` is the exact message a connection with `format=packed` receives for it.

| Name | Points | What it covers |
|---|---|---|
| `example` | 4 | One cloud small enough to check by hand, with an invalid point |
| `empty` | 0 | No points; the fields are still listed |
| `xyz-only` | 64 | No fields besides the position |
| `fusion-lidar` | 400 | `vision_class`, `instance_id`, `track_id` and `reflect`, 21 bytes a point |
| `fusion-lidar-plain` | 200 | The same fields without `reflect`, 20 bytes a point |
| `fusion-model` | 300 | A fusion model's fields: `fusion_class`, `vision_class`, `instance_id` and `reflect`, 17 bytes a point |
| `clusters` | 300 | `cluster_id` and `reflect` |
| `nan` | 64 | NaN and infinite coordinates at the start, in the middle and at the end, some in one axis only |
| `far` | 64 | A coordinate of -70 m, so a step is 4 mm |
| `range-edge` | 32 | Coordinates of 65.534 m, the farthest that keep a step of 2 mm |
| `padded` | 60 | Unused bytes in each point and after each of 3 rows, fields before and between the coordinates, a field with a count of 3, a `FLOAT64` field, and a frame name that isn't ASCII |
| `big-endian` | 100 | Big-endian point data; the packed values are little-endian |
| `truncated` | | Only `truncated.packed`: `fusion-lidar.packed` without its last 100 bytes, which a decoder must refuse |

`make.py` writes every file from a fixed seed, with its own packing code, and needs only the Python standard library. `SHA256SUMS` lists the files; check them with `sha256sum -c SHA256SUMS`.
