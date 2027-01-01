# Vision checks

Use these checks when declaring [vision limits](../../../catalog/AGENTS.md#vision) or qualifying
a changed image path. Follow [hardware-runs](../hardware-runs/SKILL.md) for the launches.

1. Check the actual processor, template and engine. To claim a one-image restriction,
   show that one works and two fail because of the count, not the context or request body.
2. Enable vision for the test. Unless restricted to one, compare two pictures across turns.
   Reverse them and check the answer follows the order. Try longer lists of distinct small
   pictures, past 32 when safe. Stop at a proven engine limit or a measured memory, latency
   or quality constraint.
3. Test each image count and pixel limit and their combination, including a large picture mixed
   with thumbnails: some processors spend a minimum number of tokens on every picture.
4. Measure peak memory under parallel requests. Compare with the estimates where sized.
   If a load exceeds the estimate, isolate count from size and startup costs. Don't raise a shared
   limit while evidence is missing or a shortfall is unexplained. Report the gap, not an assumed
   engine restriction.
5. Verify the chosen count directly on the engine and through a fresh Dotcore deployment.
   Check that Dotcore rejects one more without dropping pictures. Record releases, hardware,
   counts, sizes, results and memory impact in the change description.
