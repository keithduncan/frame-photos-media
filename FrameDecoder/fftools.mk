# Combine each upstream LGPL frontend in its own link namespace, with only
# one callable symbol exposed. This keeps the two sets of CLI globals apart.
FRAME_MEDIA_RELOC_LINKER = $(if $(FRAME_MEDIA_ZIG),"$(FRAME_MEDIA_ZIG)" ld.lld,ld)

frame-media-transcode.o: $(OBJS-ffmpeg) $(FRAME_MEDIA_MAKEFILE)
	$(FRAME_MEDIA_RELOC_LINKER) -r -o $@ $(filter %.o,$^)
	$(FRAME_MEDIA_OBJCOPY) --strip-debug --keep-global-symbol=main $@
	$(FRAME_MEDIA_OBJCOPY) --redefine-sym main=frame_media_transcode $@

frame-media-probe.o: $(OBJS-ffprobe) $(FRAME_MEDIA_MAKEFILE)
	$(FRAME_MEDIA_RELOC_LINKER) -r -o $@ $(filter %.o,$^)
	$(FRAME_MEDIA_OBJCOPY) --strip-debug --keep-global-symbol=main $@
	$(FRAME_MEDIA_OBJCOPY) --redefine-sym main=frame_media_probe $@
