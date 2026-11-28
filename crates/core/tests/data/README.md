`ntfs-testfs1.img`: a 2 MiB NTFS filesystem from the `ntfs` crate's test data
(MIT OR Apache-2.0, Colin Finck), made by its `testdata/create-testfs1.sh`:
`empty-file` (modified 2021-01-01 13:37), `file-with-12345`, `1000-bytes-file`
("12345" × 200), `sparse-file` (500005 bytes, "12345" at 0 and "11111" at the
end) and `many_subdirs\1` … `many_subdirs\512`.

The file record of `many_subdirs87` (record 255) fails its update sequence
check, which makes it a handy damaged entry for tests.
