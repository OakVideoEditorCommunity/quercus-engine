/*
 * Quercus Video Editor - Non-Linear Video Editor
 * Copyright (C) 2026 Quercus Team
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 */

/*
 * Minimal test plugin (M11 §2.4 deliverable; build.rs compiles it to a
 * shared library, assembled at run time into quercus-test-plugin.ofx.bundle
 * for the host to scan).
 *
 * filter context:
 *  - parameters: gain (Double, default 0), animatedGain (Double, default 0,
 *    animates=1, display -2..2; render reads it at the action time)
 *  - clips: Source (input, RGBA), Output
 *  - describe/describeInContext create parameters and clips;
 *  - getClipPreferences: whole chain F32+RGBA, frame rate 24;
 *  - render: fill the output image with 0.5 + animatedGain (RGBA float), alpha=1;
 *  - getRoD: project size; getRoI: return region unchanged;
 *  - isIdentity: unset → not identity;
 *  - begin/endSequenceRender: log only (status OK).
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <stdint.h>
#ifdef _WIN32
#include <windows.h>
#elif defined(__linux__)
#include <dlfcn.h>
#include <unistd.h>
#else
#include <unistd.h>
#endif

/* On Windows the plugin DLL carries its own CRT environment block: the
 * host's Rust-side std::env::set_var goes through SetEnvironmentVariableW and
 * only updates the Win32 process environment, which the CRT `_environ` that
 * getenv reads inside the plugin cannot see. Marker paths are read uniformly
 * from the Win32 process environment (plain getenv on POSIX). */
static const char *marker_env(const char *name)
{
#ifdef _WIN32
    static char buf[32768];
    DWORD n = GetEnvironmentVariableA(name, buf, (DWORD)sizeof buf);
    if (n == 0 || n >= sizeof buf)
        return NULL;
    return buf;
#else
    return getenv(name);
#endif
}

static void sequence_record(const char *name)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_SEQUENCE_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f, "%s\n", name);
    fclose(f);
}

static void lifecycle_record(const char *name)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_LIFECYCLE_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f, "%s\n", name);
    fclose(f);
}

#include "ofxCore.h"
#include "ofxColour.h"
#include "ofxDrawSuite.h"
#include "ofxGPURender.h"
#include "ofxImageEffect.h"
#include "ofxInteract.h"
#include "ofxKeySyms.h"
#include "ofxMessage.h"
#include "ofxMultiThread.h"
#include "ofxParam.h"
#include "ofxProgress.h"
#include "ofxProperty.h"

/* Real drawing for the GL end-to-end test needs GL commands (only macOS has
 * a real CGL bridge; the Linux/Windows GL bridges are stubs, so the drawing
 * code is excluded behind __APPLE__). */
#ifdef __APPLE__
#include <OpenGL/gl.h>
#elif defined(_WIN32)
#include <GL/gl.h>
#else
#include <GL/gl.h>
#endif

static OfxHost *g_host = NULL;
static int g_binary_host_seen = 0;
static const OfxPropertySuiteV1 *g_propSuite = NULL;
static const OfxImageEffectSuiteV1 *g_imageEffectSuite = NULL;
static const OfxParameterSuiteV1 *g_paramSuite = NULL;
static const OfxMessageSuiteV1 *g_messageSuite = NULL;
static const OfxProgressSuiteV1 *g_progressSuite = NULL;
static const OfxMultiThreadSuiteV1 *g_multiThreadSuite = NULL;
static const OfxImageEffectOpenGLRenderSuiteV1 *g_glSuite = NULL;
static const OfxDrawSuiteV1 *g_drawSuite = NULL;
static const OfxInteractSuiteV1 *g_interactSuite = NULL;

/* Host extensions (action and property names absent from ofxInteract.h). */
#ifndef kOfxInteractActionIdle
#define kOfxInteractActionIdle "OfxInteractActionIdle"
#endif
#ifndef kOfxInteractPropViewportSize
#define kOfxInteractPropViewportSize "QuercusOfxInteractPropViewportSize"
#endif
#ifndef kOfxInteractPropBackgroundImage
#define kOfxInteractPropBackgroundImage "OfxInteractPropBackgroundImage"
#endif

/* Push button instanceChanged call count (after pressing the button the host
 * should route kOfxActionInstanceChanged/UserEdited here). */
static int g_button_instance_changed = 0;

/* ---------- suite convenience wrappers ---------- */

/* Record one push button instanceChanged: bump the count and append a line to
 * the file named by QUERCUS_TEST_PLUGIN_INSTANCECHANGED_MARKER (for host test
 * assertions; silent when the env var is unset). */
static void record_button_instance_changed(void)
{
    g_button_instance_changed++;
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_INSTANCECHANGED_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f, "button instanceChanged count=%d\n", g_button_instance_changed);
    fclose(f);
}

static void record_parameter_instance_changed(const char *name, OfxPropertySetHandle inArgs)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_CHANGE_MARKER");
    if (!marker)
        return;
    char *reason = NULL;
    double time = 0.0;
    g_propSuite->propGetString(inArgs, kOfxPropChangeReason, 0, &reason);
    g_propSuite->propGetDouble(inArgs, kOfxPropTime, 0, &time);
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f, "instanceChanged name=%s reason=%s time=%g\n", name ? name : "",
            reason ? reason : "", time);
    fclose(f);
}

static void record_parameter_change_action(const char *action)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_CHANGE_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f, "%s\n", action);
    fclose(f);
}

static OfxStatus propSetString(OfxPropertySetHandle h, const char *name, int index, const char *v)
{
    return g_propSuite->propSetString(h, name, index, v);
}

static OfxStatus propSetStringN(OfxPropertySetHandle h, const char *name, int count, const char **v)
{
    return g_propSuite->propSetStringN(h, name, count, v);
}

static OfxStatus propSetPointer(OfxPropertySetHandle h, const char *name, int index, void *v)
{
    return g_propSuite->propSetPointer(h, name, index, v);
}

static OfxStatus propSetDoubleN(OfxPropertySetHandle h, const char *name, int count, const double *v)
{
    return g_propSuite->propSetDoubleN(h, name, count, v);
}

static OfxStatus propGetDouble(OfxPropertySetHandle h, const char *name, int index, double *v)
{
    return g_propSuite->propGetDouble(h, name, index, v);
}

static OfxStatus propGetInt(OfxPropertySetHandle h, const char *name, int index, int *v)
{
    return g_propSuite->propGetInt(h, name, index, v);
}

static OfxStatus propGetIntN(OfxPropertySetHandle h, const char *name, int count, int *v)
{
    return g_propSuite->propGetIntN(h, name, count, v);
}

static OfxStatus propGetPointer(OfxPropertySetHandle h, const char *name, int index, void **v)
{
    return g_propSuite->propGetPointer(h, name, index, v);
}

/* Negotiation-time per-clip property names: prefix_clip */
static void setClipPref(OfxPropertySetHandle out, const char *prefix, const char *clip, const char *value)
{
    char name[256];
    snprintf(name, sizeof(name), "%s_%s", prefix, clip);
    propSetString(out, name, 0, value);
}

/* ---------- setHost (mandatory first call) ---------- */

static void setHost(OfxHost *host)
{
    g_host = host;
    if (!host)
        return;
    g_propSuite = (const OfxPropertySuiteV1 *)host->fetchSuite(host->host, kOfxPropertySuite, 1);
    g_imageEffectSuite =
        (const OfxImageEffectSuiteV1 *)host->fetchSuite(host->host, kOfxImageEffectSuite, 1);
    g_paramSuite = (const OfxParameterSuiteV1 *)host->fetchSuite(host->host, kOfxParameterSuite, 1);
    g_messageSuite = (const OfxMessageSuiteV1 *)host->fetchSuite(host->host, kOfxMessageSuite, 1);
    g_progressSuite = (const OfxProgressSuiteV1 *)host->fetchSuite(host->host, kOfxProgressSuite, 1);
    g_multiThreadSuite =
        (const OfxMultiThreadSuiteV1 *)host->fetchSuite(host->host, kOfxMultiThreadSuite, 1);
    g_glSuite = (const OfxImageEffectOpenGLRenderSuiteV1 *)host->fetchSuite(
        host->host, kOfxOpenGLRenderSuite, 1);
    g_drawSuite = (const OfxDrawSuiteV1 *)host->fetchSuite(host->host, kOfxDrawSuite, 1);
    g_interactSuite = (const OfxInteractSuiteV1 *)host->fetchSuite(host->host, kOfxInteractSuite, 1);
}

/* Compile-time-prototype ABI smoke: these calls go through the vendored OFX
 * headers, so an incompatible host table fails in the plugin's own C ABI. */
static OfxStatus checkAbiDuringLoad(void)
{
    const OfxMultiThreadSuiteV1 *threads = (const OfxMultiThreadSuiteV1 *)g_host->fetchSuite(
        g_host->host, kOfxMultiThreadSuite, 1);
    if (!threads || threads->multiThreadIsSpawnedThread() != 0)
        return kOfxStatFailed;

    const OfxMessageSuiteV2 *messages =
        (const OfxMessageSuiteV2 *)g_host->fetchSuite(g_host->host, kOfxMessageSuite, 2);
    if (!messages)
        return kOfxStatFailed;
    OfxStatus st = messages->message(NULL, kOfxMessageMessage, "abi-check", "message-v2=%d", 2);
    if (st != kOfxStatOK)
        return st;
    return kOfxStatOK;
}

static OfxStatus checkAbiCreateInstance(const void *handle)
{
    if (!g_imageEffectSuite)
        return kOfxStatFailed;
    OfxImageMemoryHandle memory = NULL;
    OfxStatus st = g_imageEffectSuite->imageMemoryAlloc((OfxImageEffectHandle)handle, 64, &memory);
    if (st != kOfxStatOK || !memory)
        return kOfxStatFailed;
    st = g_imageEffectSuite->imageMemoryFree(memory);
    if (st != kOfxStatOK)
        return st;

    const OfxMessageSuiteV2 *messages =
        (const OfxMessageSuiteV2 *)g_host->fetchSuite(g_host->host, kOfxMessageSuite, 2);
    if (!messages)
        return kOfxStatFailed;
    st = messages->setPersistentMessage((void *)handle, kOfxMessageMessage,
                                        "abi-check", "persistent-v2=%d", 2);
    if (st != kOfxStatOK)
        return st;
    return messages->clearPersistentMessage((void *)handle);
}

/* ---------- action implementations ---------- */

static OfxStatus describeFilter(const void *handle, int is_gl, int temporal)
{
    if (temporal)
        g_propSuite->propSetInt(handle, kOfxImageEffectPropTemporalClipAccess, 0, 1);
    const char *comps[] = { kOfxImageComponentRGBA, kOfxImageComponentRGB, kOfxImageComponentAlpha };

    propSetString(handle, kOfxPropLabel, 0, "Quercus Test Plugin");
    propSetString(handle, kOfxImageEffectPluginPropGrouping, 0, "Quercus/测试");
    propSetStringN(handle, kOfxImageEffectPropSupportedContexts, 1,
                   &(const char *){ kOfxImageEffectContextFilter });

    /* ofxColour (M11 §4): declare OCIO colour management capability and the
     * available configs. */
    propSetString(handle, kOfxImageEffectPropColourManagementStyle, 0,
                  kOfxImageEffectColourManagementOCIO);
    {
        const char *configs[] = { "ofx-native-v1.5_aces-v1.3_ocio-v2.3" };
        propSetStringN(handle, kOfxImageEffectPropColourManagementAvailableConfigs, 1, configs);
    }

    /* GL capability (M11 §4): the GL variant declares "true" + supported
     * bit depths (F32). The CPU variant keeps the default "false". */
    if (is_gl) {
        propSetString(handle, kOfxImageEffectPropOpenGLRenderSupported, 0, "true");
        {
            const char *depths[] = { kOfxBitDepthFloat };
            propSetStringN(handle, kOfxOpenGLPropPixelDepth, 1, depths);
        }
    }

    /* Parameter family: gain (Double, with display min/max), mode (Choice,
     * two options), debug (Double, secret), label (String). */
    OfxPropertySetHandle paramProps = NULL;
    OfxStatus st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeDouble, "gain", &paramProps);
    if (st != kOfxStatOK)
        return st;
    propSetString(paramProps, kOfxPropLabel, 0, "Gain");
    {
        const double min = -2.0, max = 2.0;
        g_propSuite->propSetDouble(paramProps, kOfxParamPropDisplayMin, 0, min);
        g_propSuite->propSetDouble(paramProps, kOfxParamPropDisplayMax, 0, max);
    }

    st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeDouble, "animatedGain", &paramProps);
    if (st != kOfxStatOK)
        return st;
    propSetString(paramProps, kOfxPropLabel, 0, "Animated Gain");
    g_propSuite->propSetDouble(paramProps, kOfxParamPropDefault, 0, 0.0);
    g_propSuite->propSetDouble(paramProps, kOfxParamPropDisplayMin, 0, -2.0);
    g_propSuite->propSetDouble(paramProps, kOfxParamPropDisplayMax, 0, 2.0);
    g_propSuite->propSetInt(paramProps, kOfxParamPropAnimates, 0, 1);

    st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeChoice, "mode", &paramProps);
    if (st != kOfxStatOK)
        return st;
    propSetString(paramProps, kOfxPropLabel, 0, "Mode");
    {
        const char *options[] = { "Fast", "High" };
        g_propSuite->propSetStringN(paramProps, kOfxParamPropChoiceOption, 2, options);
    }

    st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeDouble, "debug", &paramProps);
    if (st != kOfxStatOK)
        return st;
    g_propSuite->propSetInt(paramProps, kOfxParamPropSecret, 0, 1);

    st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeString, "label", &paramProps);
    if (st != kOfxStatOK)
        return st;
    propSetString(paramProps, kOfxPropLabel, 0, "Label");

    /* push button: no value; a press notifies the plugin via instanceChanged
     * (UserEdited) (ofxCore.h kOfxActionInstanceChanged). */
    st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypePushButton, "button", &paramProps);
    if (st != kOfxStatOK)
        return st;
    propSetString(paramProps, kOfxPropLabel, 0, "Button");

    /* clips: Source + Output. */
    OfxPropertySetHandle clipProps = NULL;
    st = g_imageEffectSuite->clipDefine((OfxImageEffectHandle)handle, "Source", &clipProps);
    if (st != kOfxStatOK)
        return st;
    propSetStringN(clipProps, kOfxImageEffectPropSupportedComponents, 3, comps);
    propSetString(clipProps, kOfxPropLabel, 0, "Source");
    if (temporal)
        g_propSuite->propSetInt(clipProps, kOfxImageEffectPropTemporalClipAccess, 0, 1);

    st = g_imageEffectSuite->clipDefine((OfxImageEffectHandle)handle, "Output", &clipProps);
    if (st != kOfxStatOK)
        return st;
    propSetStringN(clipProps, kOfxImageEffectPropSupportedComponents, 3, comps);
    return kOfxStatOK;
}

static OfxStatus actionDescribe(const void *handle, int is_gl)
{
    return describeFilter(handle, is_gl, 0);
}

static OfxStatus actionGetClipPreferences(OfxPropertySetHandle outArgs)
{
    setClipPref(outArgs, "OfxImageClipPropComponents", "Source", kOfxImageComponentRGBA);
    setClipPref(outArgs, "OfxImageClipPropDepth", "Source", kOfxBitDepthFloat);
    setClipPref(outArgs, "OfxImageClipPropComponents", "Output", kOfxImageComponentRGBA);
    setClipPref(outArgs, "OfxImageClipPropDepth", "Output", kOfxBitDepthFloat);
    g_propSuite->propSetString(outArgs, kOfxImageClipPropFieldOrder, 0, kOfxImageFieldNone);
    return kOfxStatOK;
}

static OfxStatus actionGetRoD(OfxPropertySetHandle outArgs)
{
    const double rod[4] = { 0.0, 0.0, 1920.0, 1080.0 };
    propSetDoubleN(outArgs, kOfxImageEffectPropRegionOfDefinition, 4, rod);
    return kOfxStatOK;
}

static OfxStatus actionGetRoI(OfxImageEffectHandle inst, OfxPropertySetHandle inArgs,
                              OfxPropertySetHandle outArgs)
{
    /* Write the region back for each input clip (here just returning the
     * Output window unchanged is enough). */
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clipProps = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(inst, "Source", &clip, &clipProps);
    if (st != kOfxStatOK)
        return st;
    double region[4] = { 0.0, 0.0, 0.0, 0.0 };
    st = g_propSuite->propGetDoubleN(inArgs, kOfxImageEffectPropRegionOfInterest, 4, region);
    if (st != kOfxStatOK)
        return st;
    char name[256];
    snprintf(name, sizeof(name), "OfxImageEffectPropRegionOfInterest_%s", "Source");
    st = propSetDoubleN(outArgs, name, 4, region);
    fprintf(stderr, "DBG getRoI read=(%g,%g,%g,%g) set st=%d\n", region[0], region[1], region[2], region[3], st);
    if (st != kOfxStatOK)
        return st;
    return kOfxStatOK;
}

/* Exercise the same seven required properties as ofxs during both effect
 * rendering and overlay events, including before the first render. */
static OfxStatus checkClipMetadata(OfxImageEffectHandle inst, const char *name)
{
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle props = NULL;
    double rate, rawRate, range[2], rawRange[2];
    char *depth = NULL, *components = NULL;
    int continuous;
    if (g_imageEffectSuite->clipGetHandle(inst, name, &clip, &props) != kOfxStatOK ||
        propGetDouble(props, kOfxImageEffectPropFrameRate, 0, &rate) != kOfxStatOK ||
        propGetDouble(props, kOfxImageEffectPropUnmappedFrameRate, 0, &rawRate) != kOfxStatOK ||
        g_propSuite->propGetDoubleN(props, kOfxImageEffectPropFrameRange, 2, range) != kOfxStatOK ||
        g_propSuite->propGetDoubleN(props, kOfxImageEffectPropUnmappedFrameRange, 2, rawRange) != kOfxStatOK ||
        g_propSuite->propGetString(props, kOfxImageClipPropUnmappedPixelDepth, 0, &depth) != kOfxStatOK ||
        g_propSuite->propGetString(props, kOfxImageClipPropUnmappedComponents, 0, &components) != kOfxStatOK ||
        g_propSuite->propGetInt(props, kOfxImageClipPropContinuousSamples, 0, &continuous) != kOfxStatOK)
        return kOfxStatErrMissingHostFeature;
    return rate > 0 && rawRate > 0 && range[0] <= range[1] && rawRange[0] <= rawRange[1] &&
           depth && components && (continuous == 0 || continuous == 1) ? kOfxStatOK : kOfxStatFailed;
}

static OfxStatus actionRender(OfxImageEffectHandle inst, OfxPropertySetHandle inArgs)
{
    if (checkClipMetadata(inst, "Source") != kOfxStatOK ||
        checkClipMetadata(inst, "Output") != kOfxStatOK)
        return kOfxStatErrMissingHostFeature;
    const char *render_status = marker_env("QUERCUS_TEST_PLUGIN_RENDER_STATUS");
    if (render_status)
        return (OfxStatus)atoi(render_status);
    double time = 0.0;
    propGetDouble(inArgs, kOfxPropTime, 0, &time);

    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clipProps = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(inst, "Output", &clip, &clipProps);
    if (st != kOfxStatOK)
        return st;

    /* animatedGain: read through the parameter suite at the action time. */
    OfxParamHandle p = NULL;
    st = g_paramSuite->paramGetHandle((OfxParamSetHandle)inst, "animatedGain", &p, NULL);
    if (st != kOfxStatOK)
        return st;
    double v = 0.0;
    st = g_paramSuite->paramGetValueAtTime(p, time, &v);
    if (st != kOfxStatOK)
        return st;
    const float level = (float)(0.5 + v);

    OfxPropertySetHandle image = NULL;
    st = g_imageEffectSuite->clipGetImage(clip, time, NULL, &image);
    if (st != kOfxStatOK)
        return st;

    void *data = NULL;
    int rowBytes = 0;
    int bounds[4] = { 0, 0, 0, 0 };
    propGetPointer(image, kOfxImagePropData, 0, &data);
    propGetInt(image, kOfxImagePropRowBytes, 0, &rowBytes);
    propGetIntN(image, kOfxImagePropBounds, 4, bounds);

    /* Field fixture encodes input samples, parity, action time, and fetched height. */
    char *field = NULL;
    if (g_propSuite->propGetString(inArgs,kOfxImageEffectPropFieldToRender,0,&field)==0 &&
        field && strcmp(field,kOfxImageFieldNone)!=0) {
        OfxImageClipHandle src = NULL;
        OfxPropertySetHandle input = NULL;
        char *outField = NULL, *inputField = NULL;
        int ib[4], stride = 0;
        void *pixels = NULL;
        st = kOfxStatFailed;
        if (!data || g_imageEffectSuite->clipGetHandle(inst,"Source",&src,NULL) ||
            g_imageEffectSuite->clipGetImage(src,time,NULL,&input) ||
            g_propSuite->propGetString(image,kOfxImagePropField,0,&outField) ||
            !outField || strcmp(field,outField) ||
            g_propSuite->propGetString(input,kOfxImagePropField,0,&inputField) ||
            !inputField || (strcmp(inputField,field) && strcmp(inputField,kOfxImageFieldBoth)) ||
            propGetIntN(input,kOfxImagePropBounds,4,ib) ||
            propGetInt(input,kOfxImagePropRowBytes,0,&stride) ||
            propGetPointer(input,kOfxImagePropData,0,&pixels) || !pixels || ib[3]<1 ||
            ib[2]<bounds[2] || stride < ib[2]*16)
            goto release_fields;
        for(int y=0; y<bounds[3]; ++y) {
            int sy = ib[3]<bounds[3] ? y/2 : y;
            if (sy>=ib[3]) sy=ib[3]-1;
            const float *in = (const float *)((char *)pixels+(size_t)sy*stride);
            float *out = (float *)((char *)data+(size_t)y*rowBytes);
            for(int x=0;x<bounds[2];++x) {
                out[x*4]=in[x*4];
                out[x*4+1]=!strcmp(field,kOfxImageFieldUpper)?1.f:(!strcmp(field,kOfxImageFieldLower)?2.f:3.f);
                out[x*4+2]=(float)time;
                out[x*4+3]=(float)ib[3];
            }
        }
        st=kOfxStatOK;
release_fields:
        if(input) g_imageEffectSuite->clipReleaseImage(input);
        g_imageEffectSuite->clipReleaseImage(image);
        return st;
    }

    /* Progress: Start → Update(0.5) (abort if cancelled) → End. */
    if (g_progressSuite) {
        g_progressSuite->progressStart((OfxImageEffectHandle)inst, "render");
        OfxStatus ps = g_progressSuite->progressUpdate((OfxImageEffectHandle)inst, 0.5);
        if (ps != kOfxStatOK) {
            g_progressSuite->progressEnd((OfxImageEffectHandle)inst);
            return kOfxStatFailed;
        }
    }

    int w = bounds[2] - bounds[0];
    int h = bounds[3] - bounds[1];
    if (data && w > 0 && h > 0) {
        /* Constant 0.5 + animatedGain (RGBA float); alpha=1. */
        for (int y = 0; y < h; y++) {
            float *row = (float *)((char *)data + (size_t)y * (size_t)rowBytes);
            for (int x = 0; x < w; x++) {
                row[x * 4 + 0] = level;
                row[x * 4 + 1] = level;
                row[x * 4 + 2] = level;
                row[x * 4 + 3] = 1.0f;
            }
        }
    }

    g_imageEffectSuite->clipReleaseImage(image);
    if (g_progressSuite) {
        g_progressSuite->progressEnd((OfxImageEffectHandle)inst);
    }
    return kOfxStatOK;
}

/* ---------- CUDA variant: deterministic device-buffer rendering ---------- */

static OfxStatus actionGetOutputColourspace(OfxPropertySetHandle inArgs,
                                            OfxPropertySetHandle outArgs);
static void cuda_worker(unsigned int index, unsigned int count, void *arg);

typedef unsigned long long QuercusCudaDevicePtr;
typedef void *QuercusCudaStream;
typedef int QuercusCudaResult;
typedef void *QuercusCudaContext;

typedef QuercusCudaResult (*QuercusCudaCtxGetCurrent)(QuercusCudaContext *out);
typedef QuercusCudaResult (*QuercusCudaMemsetD32)(QuercusCudaDevicePtr ptr, unsigned int value,
                                                  size_t count);
typedef QuercusCudaResult (*QuercusCudaMemsetD32Async)(QuercusCudaDevicePtr ptr, unsigned int value,
                                                       size_t count, QuercusCudaStream stream);
typedef QuercusCudaResult (*QuercusCudaMemcpyDtoHAsync)(void *dst, QuercusCudaDevicePtr src,
                                                        size_t size, QuercusCudaStream stream);

static QuercusCudaCtxGetCurrent g_cuCtxGetCurrent = NULL;
static QuercusCudaMemsetD32 g_cuMemsetD32 = NULL;
static QuercusCudaMemsetD32Async g_cuMemsetD32Async = NULL;
static QuercusCudaMemcpyDtoHAsync g_cuMemcpyDtoHAsync = NULL;
static float g_cudaWorkerObserved[2][4];

static int load_cuda_driver(void)
{
    if (g_cuCtxGetCurrent && g_cuMemsetD32 && g_cuMemsetD32Async && g_cuMemcpyDtoHAsync)
        return 1;
#ifdef _WIN32
    HMODULE lib = LoadLibraryA("nvcuda.dll");
    if (!lib)
        return 0;
    g_cuCtxGetCurrent = (QuercusCudaCtxGetCurrent)GetProcAddress(lib, "cuCtxGetCurrent");
    g_cuMemsetD32 = (QuercusCudaMemsetD32)GetProcAddress(lib, "cuMemsetD32_v2");
    g_cuMemsetD32Async = (QuercusCudaMemsetD32Async)GetProcAddress(lib, "cuMemsetD32Async");
    g_cuMemcpyDtoHAsync = (QuercusCudaMemcpyDtoHAsync)GetProcAddress(lib, "cuMemcpyDtoHAsync_v2");
#elif defined(__linux__)
    void *lib = dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!lib)
        lib = dlopen("libcuda.so", RTLD_NOW | RTLD_LOCAL);
    if (!lib)
        return 0;
    *(void **)(&g_cuCtxGetCurrent) = dlsym(lib, "cuCtxGetCurrent");
    *(void **)(&g_cuMemsetD32) = dlsym(lib, "cuMemsetD32_v2");
    *(void **)(&g_cuMemsetD32Async) = dlsym(lib, "cuMemsetD32Async");
    *(void **)(&g_cuMemcpyDtoHAsync) = dlsym(lib, "cuMemcpyDtoHAsync_v2");
#else
    return 0;
#endif
    return g_cuCtxGetCurrent && g_cuMemsetD32 && g_cuMemsetD32Async && g_cuMemcpyDtoHAsync;
}

static OfxStatus actionDescribeCuda(const void *handle)
{
    char *supported = NULL;
    OfxStatus st = g_propSuite->propGetString(g_host->host, kOfxImageEffectPropCudaRenderSupported,
                                               0, &supported);
    if (st != kOfxStatOK || !supported || strcmp(supported, "true") != 0)
        return kOfxStatErrMissingHostFeature;
    st = actionDescribe(handle, 0);
    if (st != kOfxStatOK)
        return st;
    propSetString(handle, kOfxImageEffectPropCudaRenderSupported, 0, "true");
    propSetString(handle, kOfxImageEffectPropCudaStreamSupported, 0, "true");
    propSetString(handle, "OfxImageEffectPropCPURenderSupported", 0, "false");
    return kOfxStatOK;
}

typedef struct {
    OfxImageEffectHandle inst;
    void *stream;
    int status[2];
} QuercusCudaWorkerData;

static OfxStatus actionRenderCuda(OfxImageEffectHandle inst, OfxPropertySetHandle inArgs)
{
    int cuda_enabled = 0;
    g_propSuite->propGetInt(inArgs, kOfxImageEffectPropCudaEnabled, 0, &cuda_enabled);
    if (cuda_enabled != 1 || !load_cuda_driver())
        return kOfxStatGPURenderFailed;

    QuercusCudaContext context = NULL;
    if (g_cuCtxGetCurrent(&context) != 0 || !context)
        return kOfxStatGPURenderFailed;

    if (g_multiThreadSuite) {
        QuercusCudaWorkerData worker_data = { inst, NULL, { 0, 0 } };
        g_propSuite->propGetPointer(inArgs, kOfxImageEffectPropCudaStream, 0, &worker_data.stream);
        OfxStatus mt = g_multiThreadSuite->multiThread(cuda_worker, 2, &worker_data);
        if (mt != kOfxStatOK || worker_data.status[0] != 0 || worker_data.status[1] != 0)
            return kOfxStatGPURenderFailed;
    }

    double time = 0.0;
    propGetDouble(inArgs, kOfxPropTime, 0, &time);
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clip_props = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(inst, "Output", &clip, &clip_props);
    if (st != kOfxStatOK)
        return st;
    OfxPropertySetHandle image = NULL;
    st = g_imageEffectSuite->clipGetImage(clip, time, NULL, &image);
    if (st != kOfxStatOK)
        return st;

    void *data = NULL;
    void *stream = NULL;
    int row_bytes = 0;
    int bounds[4] = { 0, 0, 0, 0 };
    propGetPointer(image, kOfxImagePropData, 0, &data);
    propGetInt(image, kOfxImagePropRowBytes, 0, &row_bytes);
    propGetIntN(image, kOfxImagePropBounds, 4, bounds);
    g_propSuite->propGetPointer(inArgs, kOfxImageEffectPropCudaStream, 0, &stream);

    const int width = bounds[2] - bounds[0];
    const int height = bounds[3] - bounds[1];
    QuercusCudaResult result = 0;
    if (!data || width <= 0 || height <= 0 || row_bytes <= 0) {
        result = 1;
    } else {
        for (int y = 0; y < height && result == 0; y++) {
            QuercusCudaDevicePtr row = (QuercusCudaDevicePtr)(uintptr_t)((char *)data +
                (size_t)y * (size_t)row_bytes);
            /* 0.375f has bit pattern 0x3ec00000. Every RGBA component is
             * deliberately identical to make the device result deterministic. */
            if (stream) {
                result = g_cuMemsetD32Async(row, 0x3ec00000u, (size_t)width * 4, stream);
            } else {
                result = g_cuMemsetD32(row, 0x3ec00000u, (size_t)width * 4);
            }
        }
    }
    g_imageEffectSuite->clipReleaseImage(image);
    return result == 0 ? kOfxStatOK : kOfxStatGPURenderFailed;
}

static void cuda_worker_fetch_clip(QuercusCudaWorkerData *data, int index, const char *name)
{
    QuercusCudaContext context = NULL;
    if (g_cuCtxGetCurrent(&context) != 0 || !context) {
        data->status[index] = kOfxStatGPURenderFailed;
        return;
    }
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clip_props = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(data->inst, name, &clip, &clip_props);
    if (st != kOfxStatOK) {
        data->status[index] = st;
        return;
    }
    OfxPropertySetHandle image = NULL;
    st = g_imageEffectSuite->clipGetImage(clip, 0.0, NULL, &image);
    if (st != kOfxStatOK) {
        data->status[index] = st;
        return;
    }
    void *pixels = NULL;
    int row_bytes = 0;
    propGetPointer(image, kOfxImagePropData, 0, &pixels);
    propGetInt(image, kOfxImagePropRowBytes, 0, &row_bytes);
    if (!pixels || row_bytes <= 0)
        data->status[index] = kOfxStatFailed;
    st = g_imageEffectSuite->clipReleaseImage(image);
    if (st != kOfxStatOK) {
        data->status[index] = st;
        return;
    }
    /* The handle is gone, but the host must keep its CUDA backing alive until
     * the render stream has completed this queued read. */
    if (pixels && row_bytes >= (int)(4 * sizeof(float)) && data->stream) {
        QuercusCudaResult result = g_cuMemcpyDtoHAsync(
            g_cudaWorkerObserved[index], (QuercusCudaDevicePtr)(uintptr_t)pixels,
            4 * sizeof(float), data->stream);
        if (result != 0)
            data->status[index] = kOfxStatGPURenderFailed;
    }
}

static void cuda_worker(unsigned int index, unsigned int count, void *arg)
{
    (void)count;
    QuercusCudaWorkerData *data = (QuercusCudaWorkerData *)arg;
    cuda_worker_fetch_clip(data, (int)index, index == 0 ? "Source" : "Output");
}

static OfxStatus mainEntryCuda(const char *action, const void *handle,
                               OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxActionDescribe) == 0) {
        return actionDescribeCuda(handle);
    }
    if (strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        return actionDescribe(handle, 0);
    }
    if (strcmp(action, kOfxActionLoad) == 0) {
        return checkAbiDuringLoad();
    }
    if (strcmp(action, kOfxActionCreateInstance) == 0) {
        return checkAbiCreateInstance(handle);
    }
    if (strcmp(action, kOfxImageEffectActionGetClipPreferences) == 0) {
        return actionGetClipPreferences(outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionOfDefinition) == 0) {
        return actionGetRoD(outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionsOfInterest) == 0) {
        return actionGetRoI((OfxImageEffectHandle)handle, inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetOutputColourspace) == 0) {
        return actionGetOutputColourspace(inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionRender) == 0) {
        return actionRenderCuda((OfxImageEffectHandle)handle, inArgs);
    }
    if (strcmp(action, kOfxImageEffectActionBeginSequenceRender) == 0) {
        sequence_record("begin");
        if (g_messageSuite) {
            g_messageSuite->message(handle, kOfxMessageMessage, "sequence-begin", "");
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxImageEffectActionEndSequenceRender) == 0) {
        sequence_record("end");
        if (g_messageSuite) {
            g_messageSuite->message(handle, kOfxMessageMessage, "sequence-end", "");
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionDestroyInstance) == 0 ||
        strcmp(action, kOfxActionUnload) == 0 ||
        strcmp(action, kOfxImageEffectActionIsIdentity) == 0) {
        return kOfxStatOK;
    }
    return kOfxStatReplyDefault;
}

/* ---------- slow variant (M3): cancellation e2e test ---------- */

/* Sleep between progressUpdate calls (the host sets cancellation during the
 * render; the next progressUpdate returns non-OK and the plugin aborts). */
static void slow_sleep_ms(int ms)
{
#ifdef _WIN32
    Sleep((DWORD)ms);
#else
    usleep((useconds_t)ms * 1000);
#endif
}

/* 100 progressUpdate calls x 20ms (~2s): fill the output with constant 0.25.
 * Any progressUpdate returning non-OK (host cancellation) → kOfxStatFailed. */
static OfxStatus actionRenderSlow(OfxImageEffectHandle inst, OfxPropertySetHandle inArgs)
{
    double time = 0.0;
    propGetDouble(inArgs, kOfxPropTime, 0, &time);

    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clipProps = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(inst, "Output", &clip, &clipProps);
    if (st != kOfxStatOK)
        return st;

    OfxPropertySetHandle image = NULL;
    st = g_imageEffectSuite->clipGetImage(clip, time, NULL, &image);
    if (st != kOfxStatOK)
        return st;

    void *data = NULL;
    int rowBytes = 0;
    int bounds[4] = { 0, 0, 0, 0 };
    propGetPointer(image, kOfxImagePropData, 0, &data);
    propGetInt(image, kOfxImagePropRowBytes, 0, &rowBytes);
    propGetIntN(image, kOfxImagePropBounds, 4, bounds);

    if (g_progressSuite) {
        g_progressSuite->progressStart((OfxImageEffectHandle)inst, "slow-render");
        for (int i = 0; i < 100; i++) {
            OfxStatus ps = g_progressSuite->progressUpdate((OfxImageEffectHandle)inst,
                                                           (double)(i + 1) / 100.0);
            if (ps != kOfxStatOK) {
                g_progressSuite->progressEnd((OfxImageEffectHandle)inst);
                return kOfxStatFailed;
            }
            slow_sleep_ms(20);
        }
    }

    int w = bounds[2] - bounds[0];
    int h = bounds[3] - bounds[1];
    if (data && w > 0 && h > 0) {
        for (int y = 0; y < h; y++) {
            float *row = (float *)((char *)data + (size_t)y * (size_t)rowBytes);
            for (int x = 0; x < w; x++) {
                row[x * 4 + 0] = 0.25f;
                row[x * 4 + 1] = 0.25f;
                row[x * 4 + 2] = 0.25f;
                row[x * 4 + 3] = 1.0f;
            }
        }
    }

    g_imageEffectSuite->clipReleaseImage(image);
    if (g_progressSuite) {
        g_progressSuite->progressEnd((OfxImageEffectHandle)inst);
    }
    return kOfxStatOK;
}

/* Effect entry for the slow variant: render takes the slow path, other
 * actions delegate to the base implementation. */
static OfxStatus mainEntry(const char *action, const void *handle,
                           OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs);

static OfxStatus mainEntrySlow(const char *action, const void *handle,
                               OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxImageEffectActionRender) == 0) {
        return actionRenderSlow((OfxImageEffectHandle)handle, inArgs);
    }
    return mainEntry(action, handle, inArgs, outArgs);
}
/* ---------- ofxColour (M11 §4): GetOutputColourspace ---------- */

static OfxStatus actionGetOutputColourspace(OfxPropertySetHandle inArgs,
                                            OfxPropertySetHandle outArgs)
{
    /* Prefer the host's first preferred colourspace; otherwise cross-reference
     * the Source clip (ofxColour.h: a cross-reference is a valid write-back
     * the host must resolve). */
    int n = 0;
    g_propSuite->propGetDimension(inArgs, kOfxImageClipPropPreferredColourspaces, &n);
    if (n > 0) {
        char *pref = NULL;
        OfxStatus st = g_propSuite->propGetString(
            inArgs, kOfxImageClipPropPreferredColourspaces, 0, &pref);
        if (st == kOfxStatOK && pref) {
            propSetString(outArgs, kOfxImageClipPropColourspace, 0, pref);
            return kOfxStatOK;
        }
    }
    propSetString(outArgs, kOfxImageClipPropColourspace, 0, "OfxColourspace_Source");
    return kOfxStatOK;
}

/* ---------- isIdentity variant: pass through Source ---------- */

static OfxStatus actionIsIdentity(OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    int window[4];
    if (g_propSuite->propGetIntN(inArgs, kOfxImageEffectPropRenderWindow, 4, window) ||
        window[2] <= window[0] || window[3] <= window[1])
        return kOfxStatFailed;
    /* Always pass through Source (time-invariant) — the host should
     * short-circuit render and copy the Source frame directly. */
    char *identity = NULL;
    OfxStatus st = g_propSuite->propGetString(outArgs, kOfxPropName, 0, &identity);
    if (st != kOfxStatOK || (identity && identity[0] != '\0'))
        return kOfxStatFailed;
    propSetString(outArgs, kOfxPropName, 0, "Source");
    return kOfxStatOK;
}

/* ---------- GL variant (M11 §4): attach/detach and GL render ---------- */

static OfxStatus actionGLAttached(OfxImageEffectHandle handle)
{
    if (g_messageSuite) {
        g_messageSuite->message(handle, kOfxMessageMessage, "gl-test", "gl-attached");
    }
    return kOfxStatOK;
}

static OfxStatus actionGLDetached(OfxImageEffectHandle handle)
{
    if (g_messageSuite) {
        g_messageSuite->message(handle, kOfxMessageMessage, "gl-test", "gl-detached");
    }
    return kOfxStatOK;
}

/* GL render: fetch Source and Output textures via the OpenGL suite and report
 * their indices (host-side tests assert on captured messages). Falls back to
 * CPU render when GL is not enabled. */
static void draw_gl_test_pattern(void)
{
    /* Clear the currently bound framebuffer (the FBO the host attached for the
     * output frame) to a known colour. The Linux EGL/GL bridge is now a real
     * implementation too, so this is no longer Apple-only. */
    glClearColor(0.1f, 0.2f, 0.3f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
}

static OfxStatus actionRenderGL(OfxImageEffectHandle inst, OfxPropertySetHandle inArgs)
{
    int gl_enabled = 0;
    g_propSuite->propGetInt(inArgs, kOfxImageEffectPropOpenGLEnabled, 0, &gl_enabled);
    if (!gl_enabled) {
        return actionRender(inst, inArgs);
    }
    if (!g_glSuite) {
        return kOfxStatErrMissingHostFeature;
    }

    double time = 0.0;
    propGetDouble(inArgs, kOfxPropTime, 0, &time);

    /* Request the negotiated storage and verify the returned handle. */
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clipProps = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(inst, "Source", &clip, &clipProps);
    if (st != kOfxStatOK)
        return st;
    OfxPropertySetHandle tex = NULL;
    char *depth = NULL;
    if (g_propSuite->propGetString(clipProps, kOfxImageEffectPropPixelDepth, 0, &depth) || !depth)
        return kOfxStatFailed;
    /* Plugin pixel-store state must neither offset uploads nor leak into readback. */
    glPixelStorei(GL_UNPACK_SKIP_ROWS, 1);
    glPixelStorei(GL_PACK_SKIP_PIXELS, 1);
    st = g_glSuite->clipLoadTexture(clip, time, depth, NULL, &tex);
    GLint skip = 0;
    glGetIntegerv(GL_UNPACK_SKIP_ROWS, &skip);
    glPixelStorei(GL_UNPACK_SKIP_ROWS, 0);
    if (skip != 1)
        return kOfxStatFailed;
    if (st != kOfxStatOK)
        return st;
    char *actual = NULL;
    if (g_propSuite->propGetString(tex, kOfxImageEffectPropPixelDepth, 0, &actual)
            || !actual || strcmp(actual, depth)) {
        g_glSuite->clipFreeTexture(tex);
        return kOfxStatFailed;
    }
    int src_index = 0;
    g_propSuite->propGetInt(tex, kOfxImageEffectPropOpenGLTextureIndex, 0, &src_index);
    if (g_messageSuite) {
        g_messageSuite->message(inst, kOfxMessageMessage, "gl-test", "gl-source-index=%d", src_index);
    }
    st = g_glSuite->clipFreeTexture(tex);
    if (st != kOfxStatOK)
        return st;

    /* Output clip: clipLoadTexture(Output) (format ignored). */
    st = g_imageEffectSuite->clipGetHandle(inst, "Output", &clip, &clipProps);
    if (st != kOfxStatOK)
        return st;
    tex = NULL;
    st = g_glSuite->clipLoadTexture(clip, time, NULL, NULL, &tex);
    if (st != kOfxStatOK)
        return st;
    int out_index = 0;
    g_propSuite->propGetInt(tex, kOfxImageEffectPropOpenGLTextureIndex, 0, &out_index);
    if (g_messageSuite) {
        g_messageSuite->message(inst, kOfxMessageMessage, "gl-test", "gl-output-index=%d", out_index);
    }
    st = g_glSuite->clipFreeTexture(tex);
    if (st != kOfxStatOK)
        return st;

    /* Real drawing: clear the host-bound output FBO to a known colour
     * (0.1, 0.2, 0.3, 1.0) — the host's glReadPixels readback should return
     * that colour, end-to-end proof that the plugin really takes the GL path
     * and produces correct output. */
    draw_gl_test_pattern();

    return kOfxStatOK;
}

static OfxStatus mainEntry(const char *action, const void *handle, OfxPropertySetHandle inArgs,
                           OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxActionDescribe) == 0) {
        if (inArgs || outArgs)
            return kOfxStatFailed;
        return actionDescribe(handle, 0);
    }
    if (strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        return actionDescribe(handle, 0);
    }
    if (strcmp(action, kOfxActionLoad) == 0) {
        if (handle || inArgs || outArgs)
            return kOfxStatFailed;
        lifecycle_record("load");
        return checkAbiDuringLoad();
    }
    if (strcmp(action, kOfxActionUnload) == 0) {
        lifecycle_record("unload");
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionPurgeCaches) == 0) {
        lifecycle_record("purge");
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionSyncPrivateData) == 0) {
        lifecycle_record("sync");
        if (!g_paramSuite)
            return kOfxStatFailed;
        OfxParamHandle label = NULL;
        OfxStatus st = g_paramSuite->paramGetHandle((OfxParamSetHandle)handle, "label", &label, NULL);
        if (st != kOfxStatOK || !label)
            return st != kOfxStatOK ? st : kOfxStatFailed;
        return g_paramSuite->paramSetValue(label, "synced-private-data");
    }
    if (strcmp(action, kOfxActionCreateInstance) == 0) {
        OfxStatus st = checkAbiCreateInstance(handle);
        if (st != kOfxStatOK)
            return st;
        /* Send one message via the message suite (for facade handler
         * assertions). */
        if (g_messageSuite) {
            g_messageSuite->message(handle, kOfxMessageMessage, "test-plugin",
                                    "created id=%d", 7);
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxImageEffectActionBeginSequenceRender) == 0) {
        sequence_record("begin");
        if (g_messageSuite) {
            g_messageSuite->message(handle, kOfxMessageMessage, "sequence-begin", "");
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxImageEffectActionEndSequenceRender) == 0) {
        sequence_record("end");
        if (g_messageSuite) {
            g_messageSuite->message(handle, kOfxMessageMessage, "sequence-end", "");
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionDestroyInstance) == 0 ||
        strcmp(action, kOfxImageEffectActionIsIdentity) == 0) {
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxImageEffectActionGetClipPreferences) == 0) {
        return actionGetClipPreferences(outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionOfDefinition) == 0) {
        return actionGetRoD(outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionsOfInterest) == 0) {
        return actionGetRoI((OfxImageEffectHandle)handle, inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetOutputColourspace) == 0) {
        return actionGetOutputColourspace(inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionRender) == 0) {
        return actionRender((OfxImageEffectHandle)handle, inArgs);
    }
    if (strcmp(action, kOfxActionInstanceChanged) == 0) {
        lifecycle_record("changed");
        /* Host pressed the push button: kOfxPropName == "button",
         * kOfxPropChangeReason == kOfxChangeUserEdited. Count the button only
         * (other parameter changes stay silent). */
        char *name = NULL;
        g_propSuite->propGetString(inArgs, kOfxPropName, 0, &name);
        record_parameter_instance_changed(name, inArgs);
        if (name && strcmp(name, "button") == 0) {
            record_button_instance_changed();
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionBeginInstanceChanged) == 0 ||
        strcmp(action, kOfxActionEndInstanceChanged) == 0) {
        /* A change bracket may cover multiple parameters. */
        record_parameter_change_action(action);
        return kOfxStatOK;
    }
    return kOfxStatReplyDefault;
}

/* ---------- animation capability probe ----------
 *
 * A separate effect keeps the original descriptor stable while exercising
 * every ordinary parameter family. Two push buttons trigger deterministic
 * animation queries/writes and dynamic property writes. The trace is appended
 * to QUERCUS_TEST_PLUGIN_ANIMATION_MARKER when that variable is set. */
static void animation_record(const char *fmt, ...)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_ANIMATION_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    va_list ap;
    va_start(ap, fmt);
    vfprintf(f, fmt, ap);
    va_end(ap);
    fclose(f);
}

static OfxStatus actionDescribeAnimation(const void *handle)
{
    OfxStatus st = actionDescribe(handle, 0);
    if (st != kOfxStatOK)
        return st;

    static const struct
    {
        const char *type;
        const char *name;
    } params[] = {
        { kOfxParamTypeDouble, "probeDouble" },
        { kOfxParamTypeDouble2D, "probeDouble2D" },
        { kOfxParamTypeDouble3D, "probeDouble3D" },
        { kOfxParamTypeInteger, "probeInteger" },
        { kOfxParamTypeInteger2D, "probeInteger2D" },
        { kOfxParamTypeInteger3D, "probeInteger3D" },
        { kOfxParamTypeRGB, "probeRGB" },
        { kOfxParamTypeRGBA, "probeRGBA" },
        { kOfxParamTypeBoolean, "probeBool" },
        { kOfxParamTypeChoice, "probeChoice" },
        { kOfxParamTypeString, "probeString" },
        { "OfxParamTypeParametric", "probeParametric" },
        { kOfxParamTypeDouble, "probeStaticDouble" },
        { kOfxParamTypePushButton, "animationProbe" },
        { kOfxParamTypePushButton, "dynamicProbe" },
    };
    for (size_t i = 0; i < sizeof(params) / sizeof(params[0]); ++i) {
        OfxPropertySetHandle props = NULL;
        st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, params[i].type,
                                       params[i].name, &props);
        if (st != kOfxStatOK)
            return st;
        if (strcmp(params[i].name, "probeStaticDouble") == 0)
            g_propSuite->propSetInt(props, kOfxParamPropAnimates, 0, 0);
        if (strcmp(params[i].name, "probeChoice") == 0) {
            const char *options[] = { "Fast", "High" };
            g_propSuite->propSetStringN(props, kOfxParamPropChoiceOption, 2, options);
        }
    }
    return kOfxStatOK;
}

static OfxParamHandle animation_param(const void *handle, const char *name)
{
    OfxParamHandle param = NULL;
    if (g_paramSuite->paramGetHandle((OfxParamSetHandle)handle, name, &param, NULL) != kOfxStatOK)
        return NULL;
    return param;
}

static void animation_probe_values(const void *handle)
{
    static const struct
    {
        const char *name;
        int kind; /* 0 = double/color, 1 = integer/bool/choice, 2 = string, 3 = parametric */
    } params[] = {
        { "probeDouble", 0 },     { "probeDouble2D", 0 },
        { "probeDouble3D", 0 },   { "probeInteger", 1 },
        { "probeInteger2D", 1 },  { "probeInteger3D", 1 },
        { "probeRGB", 0 },        { "probeRGBA", 0 },
        { "probeBool", 1 },       { "probeChoice", 1 },
        { "probeString", 2 },     { "probeParametric", 3 },
        { "probeStaticDouble", 0 },
    };
    for (size_t i = 0; i < sizeof(params) / sizeof(params[0]); ++i) {
        OfxParamHandle param = animation_param(handle, params[i].name);
        if (!param) {
            animation_record("lookup %s failed\n", params[i].name);
            continue;
        }

        unsigned int keys = 99;
        OfxStatus st = g_paramSuite->paramGetNumKeys(param, &keys);
        animation_record("keys %s status=%d count=%u\n", params[i].name, st, keys);
        if (params[i].kind == 3)
            continue;

        if (params[i].kind == 2) {
            char *value = NULL;
            st = g_paramSuite->paramGetValueAtTime(param, 0.25, &value);
            animation_record("value %s status=%d value=%s\n", params[i].name, st,
                             value ? value : "");
            st = g_paramSuite->paramSetValueAtTime(param, -0.5, "animated");
            animation_record("set %s status=%d\n", params[i].name, st);
            continue;
        }

        if (params[i].kind == 0) {
            double value[4] = { -9.0, -9.0, -9.0, -9.0 };
            st = g_paramSuite->paramGetValueAtTime(param, 0.25, &value[0], &value[1],
                                                   &value[2], &value[3]);
            animation_record("value %s status=%d value=%g\n", params[i].name, st, value[0]);
            st = g_paramSuite->paramSetValueAtTime(param, -0.5, 1.0, 2.0, 3.0, 4.0);
        } else {
            int value[3] = { -9, -9, -9 };
            st = g_paramSuite->paramGetValueAtTime(param, 0.25, &value[0], &value[1],
                                                   &value[2]);
            animation_record("value %s status=%d value=%d\n", params[i].name, st, value[0]);
            st = g_paramSuite->paramSetValueAtTime(param, -0.5, 1, 2, 3);
        }
        animation_record("set %s status=%d\n", params[i].name, st);
        keys = 99;
        OfxStatus key_st = g_paramSuite->paramGetNumKeys(param, &keys);
        animation_record("keys-after-set %s status=%d count=%u\n", params[i].name, key_st,
                         keys);
    }

    OfxParamHandle scalar = animation_param(handle, "probeDouble");
    double derivative = -9.0;
    OfxStatus st = g_paramSuite->paramGetDerivative(scalar, 0.25, &derivative);
    animation_record("derivative probeDouble status=%d value=%g\n", st, derivative);
    double integral = -9.0;
    st = g_paramSuite->paramGetIntegral(scalar, -1.0, 0.25, &integral);
    animation_record("integral probeDouble status=%d value=%g\n", st, integral);

    OfxParamHandle rgb = animation_param(handle, "probeRGB");
    double rgb_derivative[3] = { -9.0, -9.0, -9.0 };
    st = g_paramSuite->paramGetDerivative(rgb, 0.25, &rgb_derivative[0], &rgb_derivative[1],
                                          &rgb_derivative[2]);
    animation_record("derivative probeRGB status=%d value=%g\n", st, rgb_derivative[0]);
    double rgb_integral[3] = { -9.0, -9.0, -9.0 };
    st = g_paramSuite->paramGetIntegral(rgb, -1.0, 0.25, &rgb_integral[0], &rgb_integral[1],
                                        &rgb_integral[2]);
    animation_record("integral probeRGB status=%d value=%g\n", st, rgb_integral[0]);
}

static void animation_probe_dynamic_properties(const void *handle)
{
    OfxParamHandle scalar = animation_param(handle, "probeDouble");
    OfxPropertySetHandle props = NULL;
    OfxStatus st = g_paramSuite->paramGetPropertySet(scalar, &props);
    animation_record("dynamic property-set status=%d\n", st);
    if (st != kOfxStatOK)
        return;

    st = g_propSuite->propSetInt(props, kOfxParamPropSecret, 0, 1);
    animation_record("dynamic Secret status=%d\n", st);
    st = g_propSuite->propSetInt(props, kOfxParamPropEnabled, 0, 0);
    animation_record("dynamic Enabled status=%d\n", st);
    st = propSetString(props, kOfxPropLabel, 0, "Dynamic Gain");
    animation_record("dynamic Label status=%d\n", st);
    st = propSetString(props, kOfxParamPropHint, 0, "Dynamic hint");
    animation_record("dynamic Hint status=%d\n", st);
    st = g_propSuite->propSetDouble(props, kOfxParamPropMin, 0, -4.0);
    animation_record("dynamic Min status=%d\n", st);
    st = g_propSuite->propSetDouble(props, kOfxParamPropMax, 0, 4.0);
    animation_record("dynamic Max status=%d\n", st);

    OfxParamHandle choice = animation_param(handle, "probeChoice");
    props = NULL;
    st = g_paramSuite->paramGetPropertySet(choice, &props);
    if (st == kOfxStatOK) {
        const char *options[] = { "One", "Two", "Three" };
        st = g_propSuite->propSetStringN(props, kOfxParamPropChoiceOption, 3, options);
    }
    animation_record("dynamic ChoiceOption status=%d\n", st);
}

static OfxStatus mainEntryAnimation(const char *action, const void *handle,
                                    OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    animation_record("action %s\n", action);
    if (strcmp(action, kOfxActionDescribe) == 0 ||
        strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        return actionDescribeAnimation(handle);
    }
    if (strcmp(action, kOfxActionInstanceChanged) == 0) {
        char *name = NULL;
        char *reason = NULL;
        double time = 0.0;
        g_propSuite->propGetString(inArgs, kOfxPropName, 0, &name);
        g_propSuite->propGetString(inArgs, kOfxPropChangeReason, 0, &reason);
        propGetDouble(inArgs, kOfxPropTime, 0, &time);
        animation_record("instanceChanged name=%s reason=%s time=%g\n",
                         name ? name : "", reason ? reason : "", time);
        if (name && strcmp(name, "animationProbe") == 0)
            animation_probe_values(handle);
        if (name && strcmp(name, "dynamicProbe") == 0)
            animation_probe_dynamic_properties(handle);
        return kOfxStatOK;
    }
    return mainEntry(action, handle, inArgs, outArgs);
}

/* GL variant entry: describe includes GL declarations; render goes through the
 * GL suite; attach/detach are reported. */
static OfxStatus mainEntryGL(const char *action, const void *handle,
                             OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxActionDescribe) == 0) {
        if (inArgs || outArgs)
            return kOfxStatFailed;
        return actionDescribe(handle, 1);
    }
    if (strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        return actionDescribe(handle, 1);
    }
    if (strcmp(action, kOfxActionLoad) == 0) {
        if (handle || inArgs || outArgs)
            return kOfxStatFailed;
        return checkAbiDuringLoad();
    }
    if (strcmp(action, kOfxActionCreateInstance) == 0) {
        return checkAbiCreateInstance(handle);
    }
    if (strcmp(action, kOfxActionDestroyInstance) == 0 ||
        strcmp(action, kOfxActionUnload) == 0 ||
        strcmp(action, kOfxImageEffectActionBeginSequenceRender) == 0 ||
        strcmp(action, kOfxImageEffectActionEndSequenceRender) == 0 ||
        strcmp(action, kOfxImageEffectActionIsIdentity) == 0) {
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionOpenGLContextAttached) == 0) {
        return actionGLAttached((OfxImageEffectHandle)handle);
    }
    if (strcmp(action, kOfxActionOpenGLContextDetached) == 0) {
        return actionGLDetached((OfxImageEffectHandle)handle);
    }
    if (strcmp(action, kOfxImageEffectActionGetClipPreferences) == 0) {
        return actionGetClipPreferences(outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionOfDefinition) == 0) {
        return actionGetRoD(outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionsOfInterest) == 0) {
        return actionGetRoI((OfxImageEffectHandle)handle, inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetOutputColourspace) == 0) {
        return actionGetOutputColourspace(inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionRender) == 0) {
        return actionRenderGL((OfxImageEffectHandle)handle, inArgs);
    }
    return kOfxStatReplyDefault;
}

/* Always-identity variant entry: isIdentity returns Source; the rest matches
 * the CPU plugin. */
static OfxStatus mainEntryID(const char *action, const void *handle,
                             OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxActionDescribe) == 0 ||
        strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        return actionDescribe(handle, 0);
    }
    if (strcmp(action, kOfxImageEffectActionIsIdentity) == 0) {
        return actionIsIdentity(inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionGetOutputColourspace) == 0) {
        return actionGetOutputColourspace(inArgs, outArgs);
    }
    return mainEntry(action, handle, inArgs, outArgs);
}

/* ---------- interact variant (M11 §5): custom UI host validation ---------- */

/* interact call log: append to the file named by
 * QUERCUS_TEST_PLUGIN_INTERACT_MARKER (for host test assertions; silent when
 * the env var is unset). */
static void interact_record(const char *fmt, ...)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_INTERACT_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    va_list ap;
    va_start(ap, fmt);
    vfprintf(f, fmt, ap);
    va_end(ap);
    fclose(f);
}

/* Record the real pen event arguments (inArgs canonical/viewport/pressure
 * properties). */
static void record_pen(const char *action, OfxPropertySetHandle inArgs)
{
    int vp[2] = { 0, 0 };
    double canon[2] = { 0.0, 0.0 };
    double pressure = 0.0;
    g_propSuite->propGetIntN(inArgs, kOfxInteractPropPenViewportPosition, 2, vp);
    g_propSuite->propGetDoubleN(inArgs, kOfxInteractPropPenPosition, 2, canon);
    g_propSuite->propGetDouble(inArgs, kOfxInteractPropPenPressure, 0, &pressure);
    interact_record("%s vp=%d,%d canon=%g,%g pressure=%g\n", action, vp[0], vp[1], canon[0],
                    canon[1], pressure);
}

/* Record the real key event arguments (keySym/keyString). */
static void record_key(const char *action, OfxPropertySetHandle inArgs)
{
    int sym = 0;
    char *s = NULL;
    g_propSuite->propGetInt(inArgs, kOfxPropKeySym, 0, &sym);
    g_propSuite->propGetString(inArgs, kOfxPropKeyString, 0, &s);
    interact_record("%s sym=%d str=%s\n", action, sym, s ? s : "");
}

/* kOfxInteractActionDraw: read inArgs (viewport/pixelScale/time/
 * backgroundImage/drawContext), setColour via the Draw suite + draw a known
 * colour swatch with native GL (rectangle 10..30 canonical). Real drawing on
 * macOS and Linux. Returns OK. */
static OfxStatus actionInteractDraw(OfxPropertySetHandle inArgs)
{
    double vp[2] = { 0.0, 0.0 };
    double scale[2] = { 1.0, 1.0 };
    double t = 0.0;
    void *bg = NULL;
    void *drawCtx = NULL;
    g_propSuite->propGetDoubleN(inArgs, kOfxInteractPropViewportSize, 2, vp);
    g_propSuite->propGetDoubleN(inArgs, kOfxInteractPropPixelScale, 2, scale);
    g_propSuite->propGetDouble(inArgs, kOfxPropTime, 0, &t);
    g_propSuite->propGetPointer(inArgs, kOfxInteractPropBackgroundImage, 0, &bg);
    g_propSuite->propGetPointer(inArgs, kOfxInteractPropDrawContext, 0, &drawCtx);

    /* Real read/write of Draw suite state: setColour writes, getColour reads
     * (host colour palette). */
    double setcol[4] = { 0.0, 0.0, 0.0, 0.0 };
    double getcol[4] = { 0.0, 0.0, 0.0, 0.0 };
    int setcol_st = kOfxStatFailed, getcol_st = kOfxStatFailed;
    if (g_drawSuite && drawCtx) {
        OfxRGBAColourF col = { 0.9f, 0.1f, 0.2f, 1.0f };
        setcol_st = g_drawSuite->setColour(drawCtx, &col);
        setcol[0] = col.r;
        setcol[1] = col.g;
        setcol[2] = col.b;
        setcol[3] = col.a;
        OfxRGBAColourF bgc = { 0.0f, 0.0f, 0.0f, 0.0f };
        getcol_st = g_drawSuite->getColour(drawCtx, kOfxStandardColourOverlayBackground, &bgc);
        getcol[0] = bgc.r;
        getcol[1] = bgc.g;
        getcol[2] = bgc.b;
        getcol[3] = bgc.a;
    }

    int draw_st = kOfxStatFailed;
#if defined(__APPLE__) || defined(__linux__)
    /* Clear to a dark background + Draw suite draws a filled rectangle
     * (canonical coordinates; the host maps them to the viewport via an
     * orthographic projection). */
    glClearColor(0.05f, 0.05f, 0.05f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    if (g_drawSuite && drawCtx) {
        OfxPointD pts[2] = { { 10.0, 10.0 }, { 30.0, 30.0 } };
        draw_st = g_drawSuite->draw(drawCtx, kOfxDrawPrimitiveRectangle, pts, 2);
    }
#else
    (void)0;
#endif

    if (marker_env("QUERCUS_TEST_LABEL") && g_drawSuite && drawCtx) {
        OfxPointD anchor = {34, 32};
        interact_record("label=%d\n", g_drawSuite->drawText(drawCtx, "OFX", &anchor, kOfxDrawTextAlignmentLeft | kOfxDrawTextAlignmentBottom));
    }
    interact_record("draw vp=%gx%g scale=%gx%g t=%g bg=%p setcol_st=%d setcol=%g,%g,%g,%g "
                    "getcol_st=%d getcol=%g,%g,%g,%g draw_st=%d\n",
                    vp[0], vp[1], scale[0], scale[1], t, bg, setcol_st, setcol[0], setcol[1],
                    setcol[2], setcol[3], getcol_st, getcol[0], getcol[1], getcol[2], getcol[3],
                    draw_st);
    return kOfxStatOK;
}

/* interact entry (declared via kOfxImageEffectPluginPropOverlayInteractV2):
 * handles interact actions only; effect-side actions always ReplyDefault
 * (the host never calls here with an effect handle). */
static OfxStatus mainEntryInteract(const char *action, const void *handle,
                                   OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    (void)handle;
    (void)outArgs;
    if (strcmp(action, kOfxActionDescribe) == 0) {
        interact_record("describe\n");
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionCreateInstance) == 0) {
        interact_record("create\n");
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxActionDestroyInstance) == 0) {
        interact_record("destroy\n");
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionDraw) == 0) {
        return actionInteractDraw(inArgs);
    }
    if (strcmp(action, kOfxInteractActionPenMotion) == 0) {
        void *effect = NULL;
        if (propGetPointer(inArgs, kOfxPropEffectInstance, 0, &effect) != kOfxStatOK ||
            checkClipMetadata((OfxImageEffectHandle)effect, "Source") != kOfxStatOK ||
            checkClipMetadata((OfxImageEffectHandle)effect, "Output") != kOfxStatOK)
            return kOfxStatErrMissingHostFeature;
        record_pen("pen_motion", inArgs);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionPenDown) == 0) {
        record_pen("pen_down", inArgs);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionPenUp) == 0) {
        record_pen("pen_up", inArgs);
        /* Model an overlay that commits a pending edit only on release. */
        if (marker_env("QUERCUS_TEST_PEN_COMMIT")) {
            void *effect = NULL;
            OfxParamHandle gain = NULL;
            if (propGetPointer(inArgs, kOfxPropEffectInstance, 0, &effect) != kOfxStatOK ||
                g_paramSuite->paramGetHandle((OfxParamSetHandle)effect, "gain", &gain, NULL) != kOfxStatOK)
                return kOfxStatFailed;
            return g_paramSuite->paramSetValue(gain, 0.375);
        }
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionKeyDown) == 0) {
        int sym = 0;
        g_propSuite->propGetInt(inArgs, kOfxPropKeySym, 0, &sym);
        record_key("key_down", inArgs);
        /* Escape → ReplyDefault (the host should pass that status through:
         * unhandled by the plugin, the event can go to other objects in the
         * view). */
        if (sym == kOfxKey_Escape)
            return kOfxStatReplyDefault;
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionKeyRepeat) == 0) {
        double t = -1, scale[2] = {0, 0};
        record_key("repeat", inArgs);
        g_propSuite->propGetDouble(inArgs,kOfxPropTime,0,&t);
        g_propSuite->propGetDoubleN(inArgs,kOfxInteractPropPixelScale,2,scale);
        interact_record("repeat t=%g scale=%gx%g\n", t, scale[0], scale[1]);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionKeyUp) == 0) {
        record_key("key_up", inArgs);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionIdle) == 0) {
        interact_record("idle\n");
        return kOfxStatOK;
    }
    /* GainFocus/LoseFocus etc.: default (ReplyDefault = unhandled, the host may
     * continue). */
    return kOfxStatReplyDefault;
}

/* Effect-side main entry of the interact variant: describe creates the
 * parameters/clips and declares the overlay interact V2 entry (pointing at
 * mainEntryInteract); other effect actions delegate to base mainEntry. */
static OfxStatus gainControl(const char *action, const void *handle,
                             OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    interact_record("control %s\n", action);
    if (strcmp(action, kOfxInteractActionDraw) == 0) {
        void *ctx = NULL;
        if (propGetPointer(inArgs, kOfxInteractPropDrawContext, 0, &ctx) != kOfxStatOK || !ctx)
            return kOfxStatFailed;
        glClearColor(0.25f, 0.5f, 0.75f, 1.f);
        glClear(GL_COLOR_BUFFER_BIT);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionPenDown) == 0 ||
        strcmp(action, kOfxInteractActionPenMotion) == 0) {
        void *effect = NULL;
        OfxParamHandle param = NULL;
        double x = 0., pressure = 0.;
        if (strcmp(action, kOfxInteractActionPenMotion) == 0 &&
            (g_propSuite->propGetDouble(inArgs, kOfxInteractPropPenPressure, 0, &pressure) != kOfxStatOK || pressure <= 0.))
            return kOfxStatReplyDefault;
        if (propGetPointer(inArgs, kOfxPropEffectInstance, 0, &effect) != kOfxStatOK ||
            g_paramSuite->paramGetHandle((OfxParamSetHandle)effect, "gain", &param, NULL) != kOfxStatOK ||
            g_propSuite->propGetDouble(inArgs, kOfxInteractPropPenPosition, 0, &x) != kOfxStatOK)
            return kOfxStatFailed;
        if (x < 0.)
            return kOfxStatReplyDefault;
        return g_paramSuite->paramSetValue(param, x / 100.);
    }
    return mainEntryInteract(action, handle, inArgs, outArgs);
}

static OfxStatus customControl(const char *action, const void *handle,
                               OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxInteractActionPenDown) == 0) {
        void *effect = NULL;
        OfxParamHandle param = NULL;
        char *value = NULL;
        if (propGetPointer(inArgs, kOfxPropEffectInstance, 0, &effect) != kOfxStatOK ||
            g_paramSuite->paramGetHandle((OfxParamSetHandle)effect, "shape", &param, NULL) != kOfxStatOK ||
            g_paramSuite->paramSetValue(param, "circle") != kOfxStatOK ||
            g_paramSuite->paramGetValue(param, &value) != kOfxStatOK ||
            !value || strcmp(value, "circle") != 0)
            return kOfxStatFailed;
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxInteractActionDraw) == 0)
        return gainControl(action, handle, inArgs, outArgs);
    return mainEntryInteract(action, handle, inArgs, outArgs);
}

static OfxStatus mainEntryInteractEffect(const char *action, const void *handle,
                                         OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxActionDescribe) == 0 ||
        strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        OfxStatus st = actionDescribe(handle, 0);
        if (st != kOfxStatOK)
            return st;
        OfxParamHandle gain = NULL;
        OfxPropertySetHandle props = NULL;
        if (g_paramSuite->paramGetHandle((OfxParamSetHandle)handle, "gain", &gain, &props) != kOfxStatOK)
            return kOfxStatFailed;
        propSetPointer(props, kOfxParamPropInteractV1, 0, (void *)gainControl);
        g_propSuite->propSetDouble(props, kOfxParamPropInteractSizeAspect, 0, 2.);
        g_propSuite->propSetDouble(props, kOfxParamPropInteractMinimumSize, 0, 40.);
        g_propSuite->propSetInt(props, kOfxParamPropInteractPreferedSize, 0, 120);
        g_propSuite->propSetInt(props, kOfxParamPropInteractPreferedSize, 1, 60);
        if (g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeCustom, "shape", &props) != kOfxStatOK)
            return kOfxStatFailed;
        propSetString(props, kOfxParamPropDefault, 0, "square");
        propSetPointer(props, kOfxParamPropInteractV1, 0, (void *)customControl);
        g_propSuite->propSetDouble(props, kOfxParamPropInteractSizeAspect, 0, 0.);
        return propSetPointer(handle, kOfxImageEffectPluginPropOverlayInteractV2, 0,
                              (void *)mainEntryInteract);
    }
    if (strcmp(action, kOfxActionInstanceChanged) == 0) {
        double t = 0.;
        propGetDouble(inArgs, kOfxPropTime, 0, &t);
        interact_record("control changed %g\n", t);
    }
    return mainEntry(action, handle, inArgs, outArgs);
}

/* ---------- mask variant: optional mask clip fixture ----------
 *
 * Filter context, clips: Source, Mask (OfxImageClipPropOptional=1 and
 * OfxImageClipPropIsMask=1), Output. Documented deterministic behaviour:
 *  - Mask connected (OfxImageClipPropConnected=1): output RGB = Source RGB
 *    x Mask red channel, alpha = Source alpha;
 *  - Mask not connected: pass Source through unchanged (output == Source).
 * Every other action matches the CPU plugin. */
static OfxStatus actionDescribeMask(const void *handle)
{
    OfxStatus st = actionDescribe(handle, 0);
    if (st != kOfxStatOK)
        return st;

    const char *comps[] = { kOfxImageComponentRGBA, kOfxImageComponentRGB, kOfxImageComponentAlpha };
    OfxPropertySetHandle clipProps = NULL;
    st = g_imageEffectSuite->clipDefine((OfxImageEffectHandle)handle, "Mask", &clipProps);
    if (st != kOfxStatOK)
        return st;
    propSetStringN(clipProps, kOfxImageEffectPropSupportedComponents, 3, comps);
    propSetString(clipProps, kOfxPropLabel, 0, "Mask");
    g_propSuite->propSetInt(clipProps, kOfxImageClipPropOptional, 0, 1);
    g_propSuite->propSetInt(clipProps, kOfxImageClipPropIsMask, 0, 1);
    return kOfxStatOK;
}

/* Fetch the clip image base/row stride/bounds; non-OK on failure. */
static OfxStatus getClipPixels(OfxImageClipHandle clip, double time, OfxPropertySetHandle *image,
                               float **data, int *rowBytes, int bounds[4])
{
    void *ptr = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetImage(clip, time, NULL, image);
    if (st != kOfxStatOK)
        return st;
    propGetPointer(*image, kOfxImagePropData, 0, &ptr);
    propGetInt(*image, kOfxImagePropRowBytes, 0, rowBytes);
    propGetIntN(*image, kOfxImagePropBounds, 4, bounds);
    *data = (float *)ptr;
    return kOfxStatOK;
}

static OfxStatus actionRenderMask(OfxImageEffectHandle inst, OfxPropertySetHandle inArgs)
{
    double time = 0.0;
    propGetDouble(inArgs, kOfxPropTime, 0, &time);

    OfxImageClipHandle outClip = NULL, srcClip = NULL, maskClip = NULL;
    OfxPropertySetHandle outProps = NULL, srcProps = NULL, maskProps = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(inst, "Output", &outClip, &outProps);
    if (st != kOfxStatOK)
        return st;
    st = g_imageEffectSuite->clipGetHandle(inst, "Source", &srcClip, &srcProps);
    if (st != kOfxStatOK)
        return st;
    st = g_imageEffectSuite->clipGetHandle(inst, "Mask", &maskClip, &maskProps);
    if (st != kOfxStatOK)
        return st;

    int maskConnected = 0;
    propGetInt(maskProps, kOfxImageClipPropConnected, 0, &maskConnected);

    OfxPropertySetHandle outImg = NULL, srcImg = NULL, maskImg = NULL;
    float *out = NULL, *src = NULL, *mask = NULL;
    int outRow = 0, srcRow = 0, maskRow = 0;
    int outB[4] = { 0, 0, 0, 0 }, srcB[4] = { 0, 0, 0, 0 }, maskB[4] = { 0, 0, 0, 0 };

    st = getClipPixels(outClip, time, &outImg, &out, &outRow, outB);
    if (st != kOfxStatOK)
        return st;
    st = getClipPixels(srcClip, time, &srcImg, &src, &srcRow, srcB);
    if (st == kOfxStatOK && maskConnected) {
        st = getClipPixels(maskClip, time, &maskImg, &mask, &maskRow, maskB);
        const char *marker = marker_env("QUERCUS_TEST_PLUGIN_MASK_MARKER");
        if (st == kOfxStatOK && marker) {
            char *depth = NULL, *components = NULL;
            g_propSuite->propGetString(maskImg, kOfxImageEffectPropPixelDepth, 0, &depth);
            g_propSuite->propGetString(maskImg, kOfxImageEffectPropComponents, 0, &components);
            FILE *log = fopen(marker, "a");
            if (log) {
                fprintf(log, "%d %d %s %s\n", maskB[2] - maskB[0], maskB[3] - maskB[1],
                        depth ? depth : "?", components ? components : "?");
                fclose(log);
            }
        }
    }
    if (st == kOfxStatOK && out && src) {
        int w = outB[2] - outB[0];
        int h = outB[3] - outB[1];
        int sw = srcB[2] - srcB[0];
        int sh = srcB[3] - srcB[1];
        if (sw < w) w = sw;
        if (sh < h) h = sh;
        if (mask) {
            int mw = maskB[2] - maskB[0];
            int mh = maskB[3] - maskB[1];
            if (mw < w) w = mw;
            if (mh < h) h = mh;
        }
        for (int y = 0; y < h; y++) {
            float *orow = (float *)((char *)out + (size_t)y * (size_t)outRow);
            const float *srow = (const float *)((const char *)src + (size_t)y * (size_t)srcRow);
            const float *mrow =
                mask ? (const float *)((const char *)mask + (size_t)y * (size_t)maskRow) : NULL;
            for (int x = 0; x < w; x++) {
                float k = mrow ? mrow[x * 4 + 0] : 1.0f;
                orow[x * 4 + 0] = srow[x * 4 + 0] * k;
                orow[x * 4 + 1] = srow[x * 4 + 1] * k;
                orow[x * 4 + 2] = srow[x * 4 + 2] * k;
                orow[x * 4 + 3] = srow[x * 4 + 3];
            }
        }
    }

    if (maskImg)
        g_imageEffectSuite->clipReleaseImage(maskImg);
    if (srcImg)
        g_imageEffectSuite->clipReleaseImage(srcImg);
    g_imageEffectSuite->clipReleaseImage(outImg);
    return st;
}

static OfxStatus mainEntryMask(const char *action, const void *handle,
                               OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    if (strcmp(action, kOfxActionDescribe) == 0 ||
        strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        return actionDescribeMask(handle);
    }
    if (strcmp(action, kOfxImageEffectActionRender) == 0) {
        return actionRenderMask((OfxImageEffectHandle)handle, inArgs);
    }
    return mainEntry(action, handle, inArgs, outArgs);
}

/* ---------- random temporal access fixture ---------- */

static void temporal_record(const char *stage, double a, double b)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_TEMPORAL_MARKER");
    if (!marker)
        return;
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f, "%s %g %g\n", stage, a, b);
    fclose(f);
}

static OfxStatus actionTemporalFramesNeeded(const void *handle, OfxPropertySetHandle inArgs,
                                            OfxPropertySetHandle outArgs)
{
    double time = 0.0;
    OfxStatus st = propGetDouble(inArgs, kOfxPropTime, 0, &time);
    if (st != kOfxStatOK)
        return st;
    const double current = time;
    OfxParamHandle mode = NULL;
    char *value = NULL;
    if (g_paramSuite->paramGetHandle((OfxParamSetHandle)handle, "sampling", &mode, NULL) != kOfxStatOK ||
        g_paramSuite->paramGetValue(mode, &value) != kOfxStatOK || !value)
        return kOfxStatFailed;
    double radius = 1.0;
    if (strcmp(value, "aspect") == 0) {
        OfxImageClipHandle clip = NULL;
        OfxPropertySetHandle props = NULL;
        if (g_imageEffectSuite->clipGetHandle((OfxImageEffectHandle)handle, "Source", &clip, &props) != kOfxStatOK ||
            propGetDouble(props, kOfxImagePropPixelAspectRatio, 0, &radius) != kOfxStatOK)
            return kOfxStatFailed;
    }
    const double range[2] = { current - radius, current + radius };
    temporal_record("getFramesNeeded", range[0], range[1]);
    return propSetDoubleN(outArgs, "OfxImageClipPropFrameRange_Source", 2, range);
}

static OfxStatus temporal_read_first(OfxImageClipHandle clip, double time, float rgba[4])
{
    OfxPropertySetHandle image = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetImage(clip, time, NULL, &image);
    if (st != kOfxStatOK)
        return st;
    void *data = NULL;
    propGetPointer(image, kOfxImagePropData, 0, &data);
    if (!data) {
        g_imageEffectSuite->clipReleaseImage(image);
        return kOfxStatFailed;
    }
    for (int c = 0; c < 4; ++c)
        rgba[c] = ((const float *)data)[c];
    return g_imageEffectSuite->clipReleaseImage(image);
}

static OfxStatus actionRenderTemporal(OfxImageEffectHandle handle,
                                      OfxPropertySetHandle inArgs)
{
    double time = 0.0;
    OfxStatus st = propGetDouble(inArgs, kOfxPropTime, 0, &time);
    if (st != kOfxStatOK)
        return st;
    OfxImageClipHandle source = NULL, output = NULL;
    OfxPropertySetHandle sourceProps = NULL, outputProps = NULL;
    st = g_imageEffectSuite->clipGetHandle(handle, "Source", &source, &sourceProps);
    if (st != kOfxStatOK)
        return st;
    st = g_imageEffectSuite->clipGetHandle(handle, "Output", &output, &outputProps);
    if (st != kOfxStatOK)
        return st;
    double range[2] = { 0.0, 0.0 };
    st = g_propSuite->propGetDoubleN(sourceProps, kOfxImageEffectPropFrameRange, 2, range);
    if (st != kOfxStatOK)
        return st;
    temporal_record("frameRange", range[0], range[1]);

    float previous[4] = { 0 }, next[4] = { 0 };
    st = temporal_read_first(source, time - 1.0, previous);
    if (st != kOfxStatOK)
        return st;
    st = temporal_read_first(source, time + 1.0, next);
    if (st != kOfxStatOK)
        return st;
    temporal_record("render", previous[0], next[0]);

    OfxPropertySetHandle image = NULL;
    st = g_imageEffectSuite->clipGetImage(output, time, NULL, &image);
    if (st != kOfxStatOK)
        return st;
    void *data = NULL;
    int rowBytes = 0, bounds[4] = { 0 };
    propGetPointer(image, kOfxImagePropData, 0, &data);
    propGetInt(image, kOfxImagePropRowBytes, 0, &rowBytes);
    propGetIntN(image, kOfxImagePropBounds, 4, bounds);
    const int w = bounds[2] - bounds[0], h = bounds[3] - bounds[1];
    if (data) {
        for (int y = 0; y < h; ++y) {
            float *row = (float *)((char *)data + (size_t)y * (size_t)rowBytes);
            for (int x = 0; x < w; ++x) {
                for (int c = 0; c < 3; ++c)
                    row[x * 4 + c] = previous[c] * 0.25f + next[c] * 0.75f;
                row[x * 4 + 3] = 1.0f;
            }
        }
    }
    return g_imageEffectSuite->clipReleaseImage(image);
}

static OfxStatus mainEntryTemporal(const char *action, const void *handle,
                                   OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    /* Opt in only in the context descriptor, leaving the root at its default. */
    if (strcmp(action, kOfxImageEffectActionDescribeInContext) == 0)
    {
        OfxStatus st = describeFilter(handle, 0, 1);
        OfxPropertySetHandle props = NULL;
        if (st != kOfxStatOK)
            return st;
        st = g_paramSuite->paramDefine((OfxParamSetHandle)handle, kOfxParamTypeCustom, "sampling", &props);
        if (st != kOfxStatOK)
            return st;
        return propSetString(props, kOfxParamPropDefault, 0, "unit");
    }
    if (strcmp(action, kOfxImageEffectActionGetFramesNeeded) == 0)
        return actionTemporalFramesNeeded(handle, inArgs, outArgs);
    if (strcmp(action, kOfxImageEffectActionRender) == 0)
        return actionRenderTemporal((OfxImageEffectHandle)handle, inArgs);
    return mainEntry(action, handle, inArgs, outArgs);
}

/* ---------- project metadata / GetTimeDomain fixtures ---------- */

static void metadata_record(const char *stage, const void *handle)
{
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_METADATA_MARKER");
    if (!marker)
        return;
    double size[2] = { 0, 0 }, offset[2] = { 0, 0 }, extent[2] = { 0, 0 };
    double par = 0.0, fps = 0.0, duration = 0.0;
    int interactive = 0;
    g_propSuite->propGetDoubleN(handle, kOfxImageEffectPropProjectSize, 2, size);
    g_propSuite->propGetDoubleN(handle, kOfxImageEffectPropProjectOffset, 2, offset);
    g_propSuite->propGetDoubleN(handle, kOfxImageEffectPropProjectExtent, 2, extent);
    propGetDouble(handle, kOfxImageEffectPropProjectPixelAspectRatio, 0, &par);
    propGetDouble(handle, kOfxImageEffectPropFrameRate, 0, &fps);
    propGetDouble(handle, kOfxImageEffectInstancePropEffectDuration, 0, &duration);
    propGetInt(handle, kOfxPropIsInteractive, 0, &interactive);
    FILE *f = fopen(marker, "a");
    if (!f)
        return;
    fprintf(f,
            "%s size=%g,%g offset=%g,%g extent=%g,%g par=%g fps=%g duration=%g interactive=%d\n",
            stage, size[0], size[1], offset[0], offset[1], extent[0], extent[1], par, fps,
            duration, interactive);
    fclose(f);
}

static OfxStatus actionDescribeMetadata(const void *handle, int transition)
{
    const char *comps[] = { kOfxImageComponentRGBA };
    const char *context = transition == 2 ? kOfxImageEffectContextGeneral : (transition ? kOfxImageEffectContextTransition : kOfxImageEffectContextGenerator);
    propSetString(handle, kOfxPropLabel, 0, transition ? "Metadata Transition" : "Metadata Generator");
    propSetStringN(handle, kOfxImageEffectPropSupportedContexts, 1, &context);
    OfxPropertySetHandle source = NULL;
    OfxStatus st = g_imageEffectSuite->clipDefine((OfxImageEffectHandle)handle, "Source", &source);
    if (st != kOfxStatOK)
        return st;
    propSetStringN(source, kOfxImageEffectPropSupportedComponents, 1, comps);
    g_propSuite->propSetInt(source, kOfxImageClipPropOptional, 0, 1);
    OfxPropertySetHandle output = NULL;
    st = g_imageEffectSuite->clipDefine((OfxImageEffectHandle)handle, "Output", &output);
    if (st != kOfxStatOK)
        return st;
    propSetStringN(output, kOfxImageEffectPropSupportedComponents, 1, comps);
    return kOfxStatOK;
}

static OfxStatus actionMetadataTimeDomain(const void *handle, OfxPropertySetHandle outArgs,
                                          int transition)
{
    (void)handle;
    const char *marker = marker_env("QUERCUS_TEST_PLUGIN_METADATA_MARKER");
    if (marker) {
        FILE *f = fopen(marker, "a");
        if (f) {
            fprintf(f, "timeDomain\n");
            fclose(f);
        }
    }
    if (transition != 2)
        return kOfxStatFailed;
    int interactive = 0;
    propGetInt(handle, kOfxPropIsInteractive, 0, &interactive);
    if (!interactive)
        return kOfxStatReplyDefault;
    const double range[2] = { 2.0, 6.0 };
    propSetDoubleN(outArgs, kOfxImageEffectPropFrameRange, 2, range);
    return kOfxStatOK;
}

static OfxStatus actionMetadataRender(const void *handle)
{
    metadata_record("render", handle);
    OfxImageClipHandle clip = NULL;
    OfxPropertySetHandle clipProps = NULL;
    OfxStatus st = g_imageEffectSuite->clipGetHandle(handle, "Output", &clip, &clipProps);
    if (st != kOfxStatOK)
        return st;
    double time = 0.0;
    OfxPropertySetHandle image = NULL;
    st = g_imageEffectSuite->clipGetImage(clip, time, NULL, &image);
    if (st != kOfxStatOK)
        return st;
    void *data = NULL;
    int rowBytes = 0, bounds[4] = { 0, 0, 0, 0 };
    propGetPointer(image, kOfxImagePropData, 0, &data);
    propGetInt(image, kOfxImagePropRowBytes, 0, &rowBytes);
    propGetIntN(image, kOfxImagePropBounds, 4, bounds);
    double size[2] = { 0, 0 }, par = 1.0, fps = 24.0, duration = 1.0, offset[2] = { 0, 0 };
    int interactive = 0;
    g_propSuite->propGetDoubleN(handle, kOfxImageEffectPropProjectSize, 2, size);
    propGetDouble(handle, kOfxImageEffectPropProjectPixelAspectRatio, 0, &par);
    propGetDouble(handle, kOfxImageEffectPropFrameRate, 0, &fps);
    propGetDouble(handle, kOfxImageEffectInstancePropEffectDuration, 0, &duration);
    g_propSuite->propGetDoubleN(handle, kOfxImageEffectPropProjectOffset, 2, offset);
    propGetInt(handle, kOfxPropIsInteractive, 0, &interactive);
    const float rgba[4] = {
        (float)(size[0] / 3840.0),
        (float)(size[1] / 2160.0),
        (float)(fps / 25.0),
        (float)(par / 1.5),
    };
    const float second[4] = {
        (float)(duration / 8.0),
        interactive ? 1.0f : 0.0f,
        (float)(offset[0] / 10.0),
        (float)(offset[1] / 20.0),
    };
    int w = bounds[2] - bounds[0], h = bounds[3] - bounds[1];
    if (data && w > 0 && h > 0) {
        for (int y = 0; y < h; y++) {
            float *row = (float *)((char *)data + (size_t)y * (size_t)rowBytes);
            for (int x = 0; x < w; x++) {
                for (int c = 0; c < 4; c++)
                    row[x * 4 + c] = rgba[c];
            }
            if (y == 0 && w > 1) {
                for (int c = 0; c < 4; c++)
                    row[4 + c] = second[c];
            }
        }
    }
    g_imageEffectSuite->clipReleaseImage(image);
    return kOfxStatOK;
}

static OfxStatus mainEntryMetadata(const char *action, const void *handle,
                                   OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs,
                                   int transition)
{
    if (strcmp(action, kOfxImageEffectActionBeginSequenceRender) == 0) {
        metadata_record("begin", handle);
        return kOfxStatOK;
    }
    (void)inArgs;
    if (strcmp(action, kOfxActionDescribe) == 0 ||
        strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) {
        /* Metadata tests intentionally mix square source frames and anamorphic projects. */
        g_propSuite->propSetInt(handle, kOfxImageEffectPropSupportsMultipleClipPARs, 0, 1);
        return actionDescribeMetadata(handle, transition);
    }
    if (strcmp(action, kOfxActionCreateInstance) == 0) {
        metadata_record("create", handle);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxImageEffectActionGetTimeDomain) == 0) {
        return actionMetadataTimeDomain(handle, outArgs, transition);
    }
    if (strcmp(action, kOfxImageEffectActionGetClipPreferences) == 0) {
        metadata_record("preferences", handle);
        return kOfxStatReplyDefault;
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionOfDefinition) == 0) {
        double rod[4] = {0, 0, 0, 0};
        propGetDouble(inArgs, kOfxPropTime, 0, &rod[2]);
        propGetDouble(handle, kOfxImageEffectInstancePropEffectDuration, 0, &rod[3]);
        propSetDoubleN(outArgs, kOfxImageEffectPropRegionOfDefinition, 4, rod);
        return kOfxStatOK;
    }
    if (strcmp(action, kOfxImageEffectActionGetRegionsOfInterest) == 0) {
        return actionGetRoI((OfxImageEffectHandle)handle, inArgs, outArgs);
    }
    if (strcmp(action, kOfxImageEffectActionRender) == 0) {
        return actionMetadataRender(handle);
    }
    if (strcmp(action, kOfxActionLoad) == 0) {
        return checkAbiDuringLoad();
    }
    if (strcmp(action, kOfxActionDestroyInstance) == 0 ||
        strcmp(action, kOfxActionUnload) == 0) {
        return kOfxStatOK;
    }
    return kOfxStatReplyDefault;
}

static OfxStatus mainEntryMetadataGenerator(const char *action, const void *handle,
                                            OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    return mainEntryMetadata(action, handle, inArgs, outArgs, 0);
}

static OfxStatus mainEntryMetadataTransition(const char *action, const void *handle,
                                             OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    return mainEntryMetadata(action, handle, inArgs, outArgs, 1);
}

/* ---------- exports ---------- */

OfxExport OfxStatus OfxSetHost(const OfxHost *host)
{
    g_binary_host_seen = host != NULL;
    return g_binary_host_seen ? kOfxStatOK : kOfxStatFailed;
}

static const OfxPlugin test_plugin = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntry,
};

static const OfxPlugin test_plugin_gl = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.gl",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryGL,
};

static const OfxPlugin test_plugin_id = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.identity",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryID,
};

static const OfxPlugin test_plugin_interact = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.interact",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryInteractEffect,
};

/* M3 cancellation e2e: slow filter (progressUpdate x20ms loop, aborts on
 * cancellation). */
static const OfxPlugin test_plugin_slow = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.slow",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntrySlow,
};

/* Optional-mask clip fixture (Resolve 21 gap: optional OFX mask input). */
static const OfxPlugin test_plugin_mask = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.mask",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryMask,
};

static const OfxPlugin test_plugin_cuda = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.cuda",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryCuda,
};

static const OfxPlugin test_plugin_temporal = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.temporal",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryTemporal,
};

static OfxStatus mainEntryMetadataGeneral(const char *action, const void *handle,
                                          OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs)
{
    return mainEntryMetadata(action, handle, inArgs, outArgs, 2);
}

static const OfxPlugin test_plugin_metadata_general = {
    kOfxImageEffectPluginApi, 1, "org.quercus.test-plugin.metadata.general",
    1, 0, setHost, mainEntryMetadataGeneral,
};

static const OfxPlugin test_plugin_metadata_generator = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.metadata.generator",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryMetadataGenerator,
};

static const OfxPlugin test_plugin_metadata_transition = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.metadata.transition",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryMetadataTransition,
};

/* Ordinary-parameter capability matrix and dynamic-property probe. */
static const OfxPlugin test_plugin_animation = {
    /* pluginApi */ kOfxImageEffectPluginApi,
    /* apiVersion */ kOfxImageEffectPluginApiVersion,
    /* pluginIdentifier */ "org.quercus.test-plugin.animation",
    /* pluginVersionMajor */ 1,
    /* pluginVersionMinor */ 0,
    /* setHost */ setHost,
    /* mainEntry */ mainEntryAnimation,
};

#include "interactive_fixtures.h"

static OfxStatus retimeEntry(const char *action, const void *handle,
                             OfxPropertySetHandle in, OfxPropertySetHandle out)
{
    if (!strcmp(action,kOfxActionDescribe) || !strcmp(action,kOfxImageEffectActionDescribeInContext)) {
        OfxStatus st=describeFilter(handle,0,1);
        if (st) return st;
        return propSetString(handle,kOfxImageEffectPropSupportedContexts,0,kOfxImageEffectContextRetimer);
    }
    /* Exercise the default dependency planner for a fractional SourceTime. */
    if (!strcmp(action,kOfxImageEffectActionGetFramesNeeded)) return kOfxStatReplyDefault;
    if (strcmp(action,kOfxImageEffectActionRender)) return mainEntry(action,handle,in,out);
    double t, sample;
    if (propGetDouble(in,kOfxPropTime,0,&t) ||
        g_paramSuite->paramGetValueAtTime(animation_param(handle,kOfxImageEffectRetimerParamName),t,&sample))
        return kOfxStatFailed;
    OperationImage images[3]={0};
    OfxStatus st=operationImage(handle,"Output",t,images);
    if (!st) st=operationImage(handle,"Source",floor(sample),images+1);
    if (!st) st=operationImage(handle,"Source",ceil(sample),images+2);
    if (!st) {
        double f=sample-floor(sample);
        int *b=images[0].bounds;
        for(int y=b[1]; y<b[3] && !st; ++y) for(int x=b[0]; x<b[2]; ++x) {
            float *dst=operationPixel(images,x,y), *a=operationPixel(images+1,x,y), *z=operationPixel(images+2,x,y);
            if (!a || !z) { st=kOfxStatFailed; break; }
            for(int k=0;k<4;++k) dst[k]=(float)(a[k]+f*(z[k]-a[k]));
        }
    }
    for(int i=0;i<3;++i) if(images[i].image) g_imageEffectSuite->clipReleaseImage(images[i].image);
    return st;
}
static const OfxPlugin retimer={kOfxImageEffectPluginApi,1,"org.quercus.test-plugin.retimer",1,0,setHost,retimeEntry};

#include "depth_fixtures.h"

OfxExport int OfxGetNumberOfPlugins(void)
{
    /* OFX 1.5 load-order check: enumeration is unavailable until the host
     * has called OfxSetHost on the binary. */
    return g_binary_host_seen ? 20 : 0;
}

OfxExport OfxPlugin *OfxGetPlugin(int nth)
{
    if (nth == 0)
        return (OfxPlugin *)&test_plugin;
    if (nth == 1)
        return (OfxPlugin *)&test_plugin_gl;
    if (nth == 2)
        return (OfxPlugin *)&test_plugin_id;
    if (nth == 3)
        return (OfxPlugin *)&test_plugin_interact;
    if (nth == 4)
        return (OfxPlugin *)&test_plugin_slow;
    if (nth == 5)
        return (OfxPlugin *)&test_plugin_mask;
    if (nth == 6)
        return (OfxPlugin *)&test_plugin_cuda;
    if (nth == 7)
        return (OfxPlugin *)&test_plugin_metadata_generator;
    if (nth == 8)
        return (OfxPlugin *)&test_plugin_metadata_transition;
    if (nth == 9)
        return (OfxPlugin *)&test_plugin_metadata_general;
    if (nth == 10)
        return (OfxPlugin *)&test_plugin_animation;
    if (nth == 11)
        return (OfxPlugin *)&test_plugin_temporal;
    if (nth == 12) return (OfxPlugin *)&tracker;
    if (nth == 13) return (OfxPlugin *)&paint;
    if (nth == 14) return (OfxPlugin *)&retimer;
    if (nth == 15) return (OfxPlugin *)&bytefx;
    if (nth == 16) return (OfxPlugin *)&shortfx;
    if (nth == 17) return (OfxPlugin *)&halffx;
    if (nth == 18) return (OfxPlugin *)&mixedfx;
    if (nth == 19) return (OfxPlugin *)&reversefx;
    return NULL;
}
