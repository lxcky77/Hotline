# Credits

## Hotline

- **[lxcky77/Hotline](https://github.com/lxcky77/Hotline)** and Hotline
  contributors: NVIDIA-first hardware-profiled fork, `play-hotline\` launcher
  family, Intel hybrid P/E topology detection and multi-tier NVIDIA hardware
  presets, Hotline vector artwork, roadmap and hardware profile documentation,
  plus earlier upstream contributions listed below (shared-memory and lock-wait
  counters, window and write-tracking audits, buffer heaps, staging trim,
  canonical static-sampler seed, and root-signature sampler slot tags).
- **[Marsietiss/Mangrove](https://github.com/Marsietiss/Mangrove)**: the direct
  parent fork Hotline builds upon — the Win32 launcher window (`apps/mangrove`),
  settings hook and preset framework, measured A/B methodology, F8 mod menu,
  pipeline cold-start work, tile-list handling, and curated ports from the
  broader VIctory community below.
- **Upstream GPL-3.0 ports in Hotline**:
  - **[DexNom/VIctory](https://github.com/DexNom/VIctory)** (ported via
    **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**):
    Series X renderer-7 upscaler patch (`prepare_upscaler`); with **James**
    (`3cde852d`): the size and console guard on it (`upscaler_mode`).
  - **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**
    contributors: XMem 8 GiB title-spare (`f72cec77`), first-fit window walk
    (`0ee9f6cf`; **sansj24k**, `victorious-gh` #3765), and title 30s watchdog
    fix (`aee4c45a`; **icdmkg2**, #1428).

## Mangrove & Upstream

Mangrove is other people's work with more on top. Names are public GitHub
handles as they appear in repository URLs, PR metadata and commit authors. The
history of this repository starts fresh; per-commit authorship lives in the
upstream repositories linked below.

- **[Marvisak/VIctory](https://github.com/Marvisak/VIctory)** and its
  contributors: loader, runtime services, Direct3D 12 back end, shader
  recompiler. Everything here is built on it.
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**:
  the NVIDIA line this fork tracks. Ported PRs: #1038 (watch_large_xmem),
  #1095, #1118, #1062, #1161, #1184 (lazy landing; with urielbeaupre),
  #1193 (swap buffers), #1242, #1243, #1343, #1348, #1356 (native mouse
  and vehicle controls), #1373, #1345, #548, #753, #501, #1005, #1007, #1041,
  #423, #45, #72, and others. Since 0.2.0-dev.6: #1299 (mrp1no; byte patch),
  #1831 (Ondra97; same idea, applied to our tree), #1407 (atk3001; sample-mask
  coverage fix), #1400, #1403 (qlfu; batched dirty marks, overlapped send
  copies), #1392 (Card::before part only), #1802, #1728, #1714 (101Leafy; texture
  read-back and copy-back work), #1891 (Melow-code; shader fix), #1860
  (cloph-dsp; shader fix with the upstream quad guard), #2072 (ArturoWolff;
  per-key shader-cache gate). In 0.3.0-dev.1: #996 (mesh records), #1183
  (seabed-dev), #1268 (prefetch idea), #1624 (mizzied), #2226, #2248 (RB-404),
  #2531, #2535 and #2542 (fuzeofficlal), #2547, and #2783 (memory-map walk). #1969 was looked at and
  not ported.
- **[codec-d/cool_fox](https://github.com/codec-d/cool_fox)** (cool_fox): base
  settings and fixes, e.g. #136; and **DoubleGhosty/cool_fox** memory ports.
- **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)**: many
  ports (copy-back, rainbow and water fixes, perf switches).
- **[TaynanGT/Vice-Tay](https://github.com/TaynanGT/Vice-Tay)** (Vice-Tay):
  #396, #397, #166 and related work.
- **[fever308/victory-corgi](https://github.com/fever308/victory-corgi)**
  (fever308): card-to-card work, wave64 mask copy, water list, retire/guard ports;
  PR #4 (frame pacing measured at host presents).
- **[avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX)**:
  frame uncap and AMD-line fixes.
- **[DexNom/VIctory](https://github.com/DexNom/VIctory)**: ray tracing fixes,
  sparse textures.
- **[dkdknight/victory-fork](https://github.com/dkdknight/victory-fork)**: wide
  card compare.
- **[ad3lre/victory-nvidia-8gb](https://github.com/ad3lre/victory-nvidia-8gb)**:
  8 GB VRAM ideas.
- **[realblastex/flamingo](https://github.com/realblastex/flamingo)** and
  **spy0eye-beep/flamingo**, **[HumanlyDev/HUMAN](https://github.com/HumanlyDev/HUMAN)**,
  **[crossducking/RAZDA4A-XEN](https://github.com/crossducking/RAZDA4A-XEN)**,
  **[maren-halv/VIctory-DXR](https://github.com/maren-halv/VIctory-DXR)**,
  **[Nereziel/Vertex](https://github.com/Nereziel/Vertex)**,
  **[Xeltax/VIcky](https://github.com/Xeltax/VIcky)** (copy-keep, 3f398f6e and
  a125ffce, ported in 0.2.0-dev.21),
  **[PiloteCode/PiloteBox](https://github.com/PiloteCode/PiloteBox)**,
  **[Peppacodes/playablegames-peppa](https://github.com/Peppacodes/playablegames-peppa)**:
  ideas and ports referenced in code comments by PR number.
- **ScarlettPort** #154 and #254: the hash-only early pipeline list.
- In 0.3.0-dev.1 also: **gurvancampion/VIctory-NVIDIA** (topology fallback, and
  readmet3xt-lab's look-up fix through it), Vice-Tay #350 and #351 (Ahmet
  BAGCI), ad3lre (BvtterFvcker; out-of-memory back-off), flamingo
  (realblastex; view words, logs), and Marvisak/VIctory #3787 (shaneth4312).
- In 0.4.0-dev.1 also: **trustno1-coder/VIctory-NVIDIA** DLSS fixes (commits
  cd02cc3a1 and 3f4c5bc86 by jhon17parizotto-byte, 374806cad (#788),
  07177e925, 6bf7ecbbb) on **readmet3xt-lab**'s Streamline route (DLSS and
  frame generation); streaming ports #3607 (tphira612), #3586 and #3592
  (fl4rion); #2185 present drain (bemfavivaEC807E52, reproduced by
  MagroDaniel, counting method and data DoubleD17; also Praisser, milesah3ad;
  in the code, off); #3500 (SackDipo; `wrote_parts`, `fence_narrow`,
  `VICTORY_LIST_BELOW_SUBMIT`; in the code, off); #938 (face-program exemption);
  #894 (the divergent-loop atomics test our cloud tile sort test is made from).
  **gurvancampion/VIctory-NVIDIA** 2d58acc5a and **readmet3xt-lab/foxhound**
  9f8838b1 (cloud tile sort fixes). **Dont-DMCA-ME/VIctory-32FPS** 108a8971
  (physical page numbers given out again; itself after avatarmanz #316).
  **Marker689/VIctory-NVIDIA** 454043c5 (a block smaller than its mapping
  opens the pages that exist), and its unlocked fault path, the same idea as
  `map_decouple` level 3. **Melsinus/VIctory-NVIDIA** b8b55ab5 (DirectStorage
  worker boost). **Marvisak/VIctory** #3635 (TG0000, after maren-halv/VIctory-Fast
  eb37550c; title thread placement, in the code, off). #1179
  (EduardoMFOliveira; neutral texture for unmade slots, the green tree tops).
  Issue #1459 (the static-sampler numbering mechanism behind the sampler-order
  fix). Vice-Tay #178/#397 (title host copies made during loading in batches).
- In 0.4.5-dev.1 also: **trustno1-coder/VIctory-NVIDIA** PR #3838 by x86
  (copy-back by memory class, on by default here; ported by hand), with the
  figures of its testers ColorC, Kassadd and NebulaeTUT; #3760 (ScymicX;
  `alias_protect_unlocked`, on); #3524 (Maverick0351a; `written_at` from
  commit a8ef506, on, the texture keep under it from fc05a1b5, and the texture
  read-back parts from 4ff3f85d); 426f5764a (101Leafy; `table_same`, on);
  #1418 (Biskwit, yeedgrthfgv), #3103 (qlfu, ghptc) and #3809 (KruIN689)
  (`submit_split`, off); #1358 (qlfu; test notes by upipibi and elsi06) and
  #3476 (nyxctura) (`bury_aside`, off); #3951 (Colej1921; `sweep_aside`,
  off); #3756 commit 88a0f30d (ScymicX) and #1094 commit be4e5689 (Bazovsky)
  (`written_epochs`, off); #3905 (dyshay) and dyshay's fork commit fb8b0cc9f7
  (`cheap_prep`, off); dyshay's port-guard commit ca21195b (#2415;
  `port_guard`, off); #3818 (stasadance; `range_memo`, off); #3753 (ScymicX;
  `land_free`, off); #3749 (Mikey970; `VICTORY_AUTO_TRIM`, off); #3604
  (mstrmoos; `open_unlocked`, off); #3650 (happyrain01; a section's heap
  opened on a view). **Marvisak/VIctory** #3878 (luciano-repetti;
  `parallel_copy_back`, off). **DoubleGhosty/cool_fox** #183 (waldyss, after
  KyleS98/VIctory-Neo; `VICTORY_OWN_CPUS`, on). **TaynanGT/Vice-Tay** #462
  (`wc_no_back`, off).
- In 0.4.5-dev.2 also: **trustno1-coder/VIctory-NVIDIA** 0f0ada190 and
  e69e39c55 (trustno1-coder; the `D3D12SDKVersion` / `D3D12SDKPath` exports,
  the delay-loaded `d3d12.dll`, the version of the runtime beside the exe) and
  **gurvancampion/VIctory-NVIDIA** 7ef182e7d (wzl271; the exports for GNU
  targets); re-implemented.
- From 0.4.5-exp: **Marsietiss/Mangrove** `dev/0.4.5-exp` 7f98128e (the switch
  registry, `VICTORY_WC_NO_BACK=2` beside the stricter `1`, the menu drawn in
  the picture, the launcher's large copy-back option). The write-combined
  no-copy-back rule itself is **readmet3xt-lab**'s (trustno1-coder/VIctory-NVIDIA
  50c15a145 and 2f81d0c85; reported by TaynanGT/Vice-Tay #462); the motion blur
  switch whose pattern that option follows is **fever308**'s (Mangrove #11).
- **fever308**: Mangrove PR #7 (the NPC stretch findings) and the 64-list test
  that showed where the stretch comes from.
- **lxcky77**: shared-memory and lock-wait counters, window and write-tracking
  audits, window idle cap and budget, staging trim, card and title buffer heaps
  (all default off); the canonical static-sampler seed and root-signature
  sampler slot tags (re-implemented, both on since 0.4.5-dev.2).
- The F8 mod menu and its PRs (#17-#19) came from Codex-assisted work.
- **[XCL](https://github.com/ivall/xcl)** (GPL-2.0-only): read for behaviour
  only; no code copied.
- Third-party notices stay in the files that carry them (e.g. the AMD MIT
  header in `crates/victory-formats/src/texture.rs`, the Valve notice in
  `crates/victory-shader/src/gfx10/opcodes.rs`).

## Third-party files in the release

- `play-coolfox/D3D12/D3D12Core.dll` (release zip only, never in this
  repository): Microsoft's DirectX 12 Agility SDK runtime 1.614.1, from the
  NuGet package Microsoft.Direct3D.D3D12, unmodified. © Microsoft
  Corporation. It is not covered by this project's licence: it is
  distributed under the Microsoft Software License Terms for Microsoft
  DirectX in `LICENSE-D3D12Core.txt`, and by using it you agree to those
  terms.

Changes in this fork were made with the help of Claude Code.
