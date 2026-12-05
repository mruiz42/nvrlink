# README screenshot stills

Pictures played in the tiles of `live.png` and `playback.png`. None is from a camera
this project has connected to, and none shows an identifiable person. `driveway.png`,
`yard.png` and `gate.png` are the same files as the detector fixtures (see
`crates/detect/tests/fixtures/SOURCES.md`). `porch.png` was added for a fourth tile.

Checked on 2026-12-04.

| File | Size | Source | Licence | Changes |
|---|---|---|---|---|
| `stills/driveway.png` | 640×420 | [TGSIs in car park driveway Townsville 104 9310.jpg](https://commons.wikimedia.org/wiki/File:TGSIs_in_car_park_driveway_Townsville_104_9310.jpg), John Robert McPherson | CC0 1.0 | same file as `carpark.png` |
| `stills/yard.png` | 640×480 | [Big dog in backyard.jpg](https://commons.wikimedia.org/wiki/File:Big_dog_in_backyard.jpg), Leon Brooks | public domain | same file as `dog.png` |
| `stills/gate.png` | 640×480 | [Black-tailed buck by night (7000602924).jpg](https://commons.wikimedia.org/wiki/File:Black-tailed_buck_by_night_(7000602924).jpg), U.S. Fish and Wildlife Service | public domain (work of a US federal agency) | same file as `night_animal.png`. The JPEG's EXIF carries a stray "Copyright 2002" string; the Commons page is the authority and lists the file as public domain |
| `stills/porch.png` | 640×480 | [Garden on the Stoop (Unsplash).jpg](https://commons.wikimedia.org/wiki/File:Garden_on_the_Stoop_(Unsplash).jpg), Annie Spratt | CC0 1.0 | scaled to 640 wide, then a centre crop to 480 tall |

`ci/make-readme-clips.sh` turns each still into a short H.264 clip. `ci/readme-shots.sh`
plays those clips in nvrlink and saves the two screenshots next to this file.
