/* Depth-specific CPU effects. Validate the negotiated contract at both
 * handles before touching pixels. Mixed converts Byte to Short. */
static int depthBytes(const char *depth)
{
    if (!strcmp(depth,kOfxBitDepthFloat)) return 4;
    return !strcmp(depth,kOfxBitDepthByte) ? 1 : 2;
}

static OfxStatus depthImage(const void *handle, const char *name, double t,
                            const char *depth, OperationImage *img)
{
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle props = NULL;
    char *value = NULL;
    if (g_imageEffectSuite->clipGetHandle((OfxImageEffectHandle)handle,name,&clip,&props) ||
        g_propSuite->propGetString(props,kOfxImageEffectPropPixelDepth,0,&value) ||
        !value || strcmp(value,depth)) return kOfxStatFailed;
    if (operationImage(handle,name,t,img) ||
        g_propSuite->propGetString(img->image,kOfxImageEffectPropPixelDepth,0,&value) ||
        !value || strcmp(value,depth) || !img->data ||
        img->stride!=(img->bounds[2]-img->bounds[0])*4*depthBytes(depth))
        return kOfxStatFailed;
    return kOfxStatOK;
}

static OfxStatus depthEntry(const char *src, const char *dst, const char *action, const void *handle,
                            OfxPropertySetHandle in, OfxPropertySetHandle out)
{
    int mixed=strcmp(src,dst)!=0;
    if (!strcmp(action,kOfxActionDescribe) || !strcmp(action,kOfxImageEffectActionDescribeInContext)) {
        OfxStatus st=describeFilter(handle,0,0);
        if (st) return st;
        const char *supported[]={src,dst};
        g_propSuite->propSetInt(handle,kOfxImageEffectPropSupportsMultipleClipDepths,0,mixed);
        return propSetStringN(handle,kOfxImageEffectPropSupportedPixelDepths,mixed?2:1,supported);
    }
    if (!strcmp(action,kOfxImageEffectActionGetClipPreferences)) {
        if (!mixed) return kOfxStatReplyDefault;
        if (propSetString(out,"OfxImageClipPropDepth_Source",0,src)) return kOfxStatFailed;
        return propSetString(out,"OfxImageClipPropDepth_Output",0,dst);
    }
    if (strcmp(action,kOfxImageEffectActionRender)) return mainEntry(action,handle,in,out);
    OperationImage a={0}, b={0};
    double t;
    OfxStatus st=propGetDouble(in,kOfxPropTime,0,&t);
    if (!st) st=depthImage(handle,"Source",t,src,&a);
    if (!st) st=depthImage(handle,"Output",t,dst,&b);
    if (!st && memcmp(a.bounds,b.bounds,sizeof(a.bounds))) st=kOfxStatFailed;
    if (!st) for(int y=0; y<b.bounds[3]-b.bounds[1]; ++y) {
        unsigned char *s=(unsigned char *)a.data+y*a.stride;
        unsigned char *d=(unsigned char *)b.data+y*b.stride;
        if (!mixed) memcpy(d,s,b.stride);
        else if (!strcmp(src,kOfxBitDepthFloat)) {
            for(int i=0;i<b.stride;i++) {
                float v;
                memcpy(&v, s + 4*i, sizeof(v));
                d[i] = v <= 0 ? 0 : v >= 1 ? 255 : (unsigned char)(v * 255 + 0.5f);
            }
        } else for(int i=0;i<a.stride;i++) d[2*i]=d[2*i+1]=s[i];
    }
    if (a.image) g_imageEffectSuite->clipReleaseImage(a.image);
    if (b.image) g_imageEffectSuite->clipReleaseImage(b.image);
    return st;
}

#define DEPTH_PLUGIN(name,source,dest) \
static OfxStatus name##Entry(const char *a,const void *h,OfxPropertySetHandle i,OfxPropertySetHandle o) \
{ return depthEntry(source,dest,a,h,i,o); } \
static const OfxPlugin name = {kOfxImageEffectPluginApi,1,"org.quercus.test-plugin." #name,1,0,setHost,name##Entry}
DEPTH_PLUGIN(bytefx,kOfxBitDepthByte,kOfxBitDepthByte);
DEPTH_PLUGIN(shortfx,kOfxBitDepthShort,kOfxBitDepthShort);
DEPTH_PLUGIN(halffx,kOfxBitDepthHalf,kOfxBitDepthHalf);
DEPTH_PLUGIN(mixedfx,kOfxBitDepthByte,kOfxBitDepthShort);
DEPTH_PLUGIN(reversefx,kOfxBitDepthFloat,kOfxBitDepthByte);
