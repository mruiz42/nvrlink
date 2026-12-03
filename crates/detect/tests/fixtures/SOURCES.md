# Test fixture sources

Images for the model-backed tests in `../fixtures.rs`. All come from Wikimedia Commons, are
CC0 or public domain, and show nobody identifiable (the one person is a distant figure about
25 px wide at 640 px frame width, standing at a car boot). None comes from a user's
camera. Commons pages were checked on 2026-12-03.

Every file is converted to 8-bit RGB PNG with `ffmpeg` (area-averaged downscale, no other
edits), so the tests need no JPEG decoder.

| Fixture | Size | Source (Commons file page) | Licence | Changes |
|---|---|---|---|---|
| `carpark.png` | 640x420 | [TGSIs in car park driveway Townsville 104 9310.jpg](https://commons.wikimedia.org/wiki/File:TGSIs_in_car_park_driveway_Townsville_104_9310.jpg), John Robert McPherson | CC0 1.0 | scaled from 2080x1368 to 640 wide |
| `carpark_grey.png` | 640x420 | same photo | CC0 1.0 | as `carpark.png`, then desaturated (an infrared-style picture) |
| `empty_pavement.png` | 427x252 | same photo | CC0 1.0 | scaled as above, then cropped to the empty paving at the lower left (no car, no person) |
| `dog.png` | 640x480 | [Big dog in backyard.jpg](https://commons.wikimedia.org/wiki/File:Big_dog_in_backyard.jpg), Leon Brooks | public domain | scaled from 2560x1920 to 640x480 |
| `night_animal.png` | 640x480 | [Black-tailed buck by night (7000602924).jpg](https://commons.wikimedia.org/wiki/File:Black-tailed_buck_by_night_(7000602924).jpg), U.S. Fish and Wildlife Service | public domain (work of a US federal agency) | scaled from 2592x1944 to 640x480 |
| `empty_synthetic.png` | 640x640 | [Four lane cycleway with sidewalk on both sides.png](https://commons.wikimedia.org/wiki/File:Four_lane_cycleway_with_sidewalk_on_both_sides.png), BYM - Ola Juul Holm | CC0 1.0 | flattened from transparent onto white, scaled from 3469x3469 to 640x640 |

Notes:

- `night_animal.png`: the JPEG's EXIF carries a stray "Copyright 2002" string (the trail
  camera's factory default). The Commons page is the authority: it lists the file as public
  domain, uploaded from the USFWS Flickr account, so it is used.
- `empty_synthetic.png` is a vector-style render with two bicycle pictograms on the road. The
  models don't read them as bicycles, and the test keeps that honest.
- The fixtures are deliberately small (about 1.9 MB together). Tests that need a different
  frame size (NV12, a 2560x1680 main stream, a panned copy for the moving filter) derive it in
  code.
