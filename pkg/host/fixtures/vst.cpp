#include <pluginterfaces/base/ibstream.h>
#include <pluginterfaces/gui/iplugview.h>
#include <pluginterfaces/vst/ivstaudioprocessor.h>
#include <pluginterfaces/vst/ivsteditcontroller.h>
#include <pluginterfaces/vst/ivstevents.h>
#include <pluginterfaces/vst/ivstmidicontrollers.h>
#include <pluginterfaces/vst/ivstparameterchanges.h>
#include <pluginterfaces/vst/ivstprocesscontext.h>
#include <pluginterfaces/vst/ivstunits.h>
#include <atomic>
#include <string>
#include "probe.hpp"

namespace {
using namespace Steinberg;
using namespace Steinberg::Vst;
const TUID ids[] = {INLINE_UID(0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF01),
                    INLINE_UID(0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF02)};
const char *names[] = {"Probe Synth", "Probe Effect"};
bool same(const TUID a, const TUID b) { return !memcmp(a, b, 16); }
void title(String128 out, const char16_t *text) { std::char_traits<char16_t>::copy(out, text, std::char_traits<char16_t>::length(text) + 1); }

class View final : public IPlugView, public Linux::ITimerHandler {
    std::atomic<uint32> refs{1};
    IPlugFrame *frame = nullptr;
    Linux::IRunLoop *loop = nullptr;
    probe::Editor editor;
    IComponentHandler *handler;
    double &gain;
public:
    View(IComponentHandler *handler, double &gain) : handler(handler), gain(gain) {}
    tresult queryInterface(const TUID iid, void **obj) override {
        if (same(iid, FUnknown_iid) || same(iid, IPlugView_iid)) *obj = static_cast<IPlugView *>(this);
        else if (same(iid, Linux::ITimerHandler_iid)) *obj = static_cast<Linux::ITimerHandler *>(this);
        else { *obj = nullptr; return kNoInterface; }
        addRef(); return kResultOk;
    }
    uint32 addRef() override { return ++refs; }
    uint32 release() override { auto n = --refs; if (!n) delete this; return n; }
    tresult isPlatformTypeSupported(FIDString type) override { return !strcmp(type, kPlatformTypeX11EmbedWindowID) ? kResultOk : kResultFalse; }
    tresult setFrame(IPlugFrame *f) override { frame = f; return kResultOk; }
    tresult attached(void *parent, FIDString type) override {
        void *p = nullptr;
        if (!frame || isPlatformTypeSupported(type) != kResultOk || !editor.open(reinterpret_cast<uintptr_t>(parent)) ||
            frame->queryInterface(Linux::IRunLoop_iid, &p) != kResultOk) return kResultFalse;
        loop = static_cast<Linux::IRunLoop *>(p);
        return loop->registerTimer(this, 20);
    }
    tresult removed() override {
        if (loop) { loop->unregisterTimer(this); loop->release(); loop = nullptr; }
        editor.close(); return kResultOk;
    }
    void onTimer() override {
        if (editor.poll(gain) && handler) {
            handler->beginEdit(7); handler->performEdit(7, gain); handler->endEdit(7);
        }
    }
    tresult getSize(ViewRect *r) override { *r = ViewRect(0, 0, 300, 80); return kResultOk; }
    tresult onSize(ViewRect *r) override { return r->getWidth() == 300 && r->getHeight() == 80 ? kResultOk : kResultFalse; }
    tresult checkSizeConstraint(ViewRect *r) override { return getSize(r); }
    tresult canResize() override { return kResultFalse; }
    tresult onFocus(TBool) override { return kResultFalse; }
    tresult onWheel(float) override { return kResultFalse; }
    tresult onKeyDown(char16, int16, int16) override { return kResultFalse; }
    tresult onKeyUp(char16, int16, int16) override { return kResultFalse; }
};

class Processor final : public IComponent, public IAudioProcessor, public IEditController, public IMidiMapping,
                        public INoteExpressionController, public IUnitInfo, public probe::Voice {
    std::atomic<uint32> refs{1};
    IComponentHandler *handler = nullptr;
    bool requested = false, active = false, processing = false;
    double onset_tuning = 0;
    void apply(const Event &e) {
        if (e.type == Event::kNoteOnEvent) {
            auto &n = e.noteOn;
            trace.event(e.sampleOffset, "on", n.channel, n.pitch, n.noteId, n.velocity, n.tuning);
            note(true, n.pitch, n.noteId, n.velocity);
            onset_tuning = tuning = n.tuning / 100.;
        } else if (e.type == Event::kNoteOffEvent) {
            auto &n = e.noteOff;
            trace.event(e.sampleOffset, "off", n.channel, n.pitch, n.noteId, n.velocity, n.tuning);
            note(false, n.pitch, n.noteId, n.velocity);
        } else if (e.type == Event::kPolyPressureEvent) {
            auto &n = e.polyPressure;
            trace.event(e.sampleOffset, "pressure", n.channel, n.pitch, n.noteId, n.pressure);
            if (n.noteId == id) pressure = n.pressure;
        } else if (e.type == Event::kNoteExpressionValueEvent) {
            auto &n = e.noteExpressionValue;
            trace.event(e.sampleOffset, "expression", -1, -1, n.noteId, n.value, n.typeId);
            if (n.noteId != id) return;
            if (n.typeId == kTuningTypeID) tuning = onset_tuning + 240 * (n.value - .5);
            if (e.noteExpressionValue.typeId == kVolumeTypeID) volume = 4 * e.noteExpressionValue.value;
        }
    }
public:
    explicit Processor(bool synth) : Voice(synth) {}
    tresult queryInterface(const TUID iid, void **obj) override {
        if (same(iid, IComponent_iid) || same(iid, FUnknown_iid) || same(iid, IPluginBase_iid)) *obj = static_cast<IComponent *>(this);
        else if (same(iid, IAudioProcessor_iid)) *obj = static_cast<IAudioProcessor *>(this);
        else if (same(iid, IEditController_iid)) *obj = static_cast<IEditController *>(this);
        else if (same(iid, IMidiMapping_iid)) *obj = static_cast<IMidiMapping *>(this);
        else if (same(iid, IUnitInfo_iid)) *obj = static_cast<IUnitInfo *>(this);
        else if (same(iid, INoteExpressionController_iid)) *obj = static_cast<INoteExpressionController *>(this);
        else { *obj = nullptr; return kNoInterface; }
        addRef(); return kResultOk;
    }
    uint32 addRef() override { return ++refs; }
    uint32 release() override { auto n = --refs; if (!n) delete this; return n; }
    tresult initialize(FUnknown *host) override { return host ? kResultOk : kInvalidArgument; }
    tresult terminate() override { return active ? kResultFalse : kResultOk; }
    tresult getControllerClassId(TUID) override { return kResultFalse; }
    tresult setIoMode(IoMode mode) override { offline = mode == kOfflineProcessing; return kResultOk; }
    int32 getBusCount(MediaType type, BusDirection dir) override {
        if (type == kAudio) return dir == kOutput ? 1 : instrument ? 0 : 2;
        return instrument && (dir == kInput || probe::fault("note-output")) ? 1 : 0;
    }
    tresult getBusInfo(MediaType type, BusDirection dir, int32 index, BusInfo &info) override {
        if (index < 0 || index >= getBusCount(type, dir)) return kInvalidArgument;
        info = {}; info.mediaType = type; info.direction = dir; info.channelCount = type == kAudio ? 2 : 16;
        info.busType = index ? kAux : kMain; info.flags = BusInfo::kDefaultActive;
        title(info.name, index ? u"Sidechain" : u"Main"); return kResultOk;
    }
    tresult getRoutingInfo(RoutingInfo &, RoutingInfo &) override { return kNotImplemented; }
    tresult activateBus(MediaType type, BusDirection dir, int32 i, TBool) override { return i < getBusCount(type, dir) ? kResultOk : kInvalidArgument; }
    tresult setActive(TBool state) override { active = state; if (!active) reset(); return kResultOk; }
    tresult setState(IBStream *s) override {
        probe::Settings value;
        int32 got = 0;
        if (s->read(&value, 16, &got) != kResultOk || got != 16 || !value.valid(false)) return kResultFalse;
        settings = value; return kResultOk;
    }
    tresult getState(IBStream *s) override { return s->write(&settings, 16); }
    tresult setComponentState(IBStream *s) override { return setState(s); }
    tresult setBusArrangements(SpeakerArrangement *, int32 n, SpeakerArrangement *, int32 m) override {
        return n == getBusCount(kAudio, kInput) && m == 1 ? kResultOk : kResultFalse;
    }
    tresult getBusArrangement(BusDirection, int32, SpeakerArrangement &arr) override { arr = SpeakerArr::kStereo; return kResultOk; }
    tresult canProcessSampleSize(int32 size) override { return size == kSample32 ? kResultOk : kResultFalse; }
    uint32 getLatencySamples() override { return probe::fault("latency") ? 19 : latency; }
    uint32 getTailSamples() override { return 32; }
    tresult setupProcessing(ProcessSetup &setup) override {
        rate = setup.sampleRate; offline = setup.processMode == kOffline; return canProcessSampleSize(setup.symbolicSampleSize);
    }
    tresult setProcessing(TBool enabled) override {
        processing = enabled;
        if (!enabled) reset();
        return active ? kResultOk : kResultFalse;
    }
    tresult process(ProcessData &b) override {
        if (probe::fault("process")) abort();
        if (probe::fault("hang")) for (;;) pause();
        if (!requested && handler && probe::fault("restart")) { requested = true; handler->restartComponent(kLatencyChanged); }
        auto *clock = b.processContext;
        if (!active || !processing || !clock || (clock->tempo <= 0 && b.inputEvents && b.inputEvents->getEventCount()) ||
            (b.numSamples && probe::fault("transport") &&
            (!offline || clock->tempo != 97 || clock->timeSigNumerator != 7))) return kResultFalse;
        if (b.numSamples && !rendezvous('V', clock->state & ProcessContext::kPlaying)) return kResultFalse;
        trace.begin(clock->projectTimeSamples, b.numSamples);
        if (b.numSamples && probe::fault("timeline") && (clock->state & ProcessContext::kPlaying)) {
            constexpr uint32 required = ProcessContext::kProjectTimeMusicValid | ProcessContext::kBarPositionValid |
                                        ProcessContext::kTimeSigValid | ProcessContext::kTempoValid | ProcessContext::kContTimeValid;
            if ((clock->state & required) != required || clock->tempo != 120) return kResultFalse;
            transport(clock->continousTimeSamples == 0, clock->timeSigNumerator, clock->timeSigDenominator,
                      -1, clock->projectTimeMusic, clock->barPositionMusic);
        }
        int32 next = 0;
        auto *events = b.inputEvents;
        bool echo = instrument && probe::fault("note-output");
        auto *changes = b.inputParameterChanges;
        for (int32 i = 0; i < std::max(b.numSamples, 1); ++i) {
            if (changes) for (int32 j = 0; j < changes->getParameterCount(); ++j) {
                auto *q = changes->getParameterData(j);
                for (int32 k = 0; k < q->getPointCount(); ++k) {
                    int32 offset; double v;
                    if (q->getPoint(k, offset, v) == kResultOk && offset == i) {
                        trace.event(i, "param", -1, -1, -1, v, q->getParameterId());
                        parameter(q->getParameterId(), v);
                    }
                }
            }
            while (events && next < events->getEventCount()) {
                Event event{};
                if (events->getEvent(next, event) != kResultOk || event.sampleOffset != i) break;
                apply(event); ++next;
                if (echo && (event.type == Event::kNoteOnEvent || event.type == Event::kNoteOffEvent) &&
                    (!b.outputEvents || b.outputEvents->addEvent(event) != kResultOk)) return kResultFalse;
            }
            if (!b.numSamples) break;
            float output = instrument ? sample() : 0;
            for (int ch = 0; ch < 2; ++ch) b.outputs[0].channelBuffers32[ch][i] = delayed(ch, instrument ? output :
                effect(b.inputs[0].channelBuffers32[ch][i], b.inputs[1].channelBuffers32[ch][i]));
        }
        if (events && next != events->getEventCount()) return kResultFalse;
        if (b.numSamples && timing(clock->state & ProcessContext::kPlaying) && handler)
            handler->restartComponent(kLatencyChanged);
        if (!requested && handler && probe::fault("edit") && (clock->state & ProcessContext::kPlaying)) {
            requested = true;
            settings.gain = .25;
            handler->beginEdit(7); handler->performEdit(7, settings.gain); handler->endEdit(7);
        }
        return kResultOk;
    }
    int32 getParameterCount() override { return instrument ? 4 : 2; }
    tresult getParameterInfo(int32 i, ParameterInfo &p) override {
        if (i < 0 || i >= getParameterCount()) return kInvalidArgument;
        p = {}; p.id = i + 7; p.stepCount = i == 1 ? 4 : 0;
        title(p.title, i == 0 ? u"Gain" : i == 1 ? u"Mode" : i == 2 ? u"Modulation" : u"Wheel");
        p.flags = ParameterInfo::kCanAutomate; p.defaultNormalizedValue = i == 0 ? .5 : i == 1 ? 0 : i == 2 ? 1 : 8192. / 16383;
        return kResultOk;
    }
    tresult getParamStringByValue(ParamID, double x, String128 out) override {
        auto text = std::to_string(x);
        std::copy(text.begin(), text.end(), out); out[text.size()] = 0; return kResultOk;
    }
    tresult getParamValueByString(ParamID, TChar *s, double &x) override {
        std::string text;
        while (*s && *s < 128) text += char(*s++);
        return sscanf(text.c_str(), "%lf", &x) == 1 ? kResultOk : kResultFalse;
    }
    double normalizedParamToPlain(ParamID id, double x) override { return id == 8 ? x * 4 : x; }
    double plainParamToNormalized(ParamID id, double x) override { return id == 8 ? x / 4 : x; }
    double getParamNormalized(ParamID id) override { return value(id); }
    tresult setParamNormalized(ParamID id, double x) override { parameter(id, x); return kResultOk; }
    tresult setComponentHandler(IComponentHandler *h) override { handler = h; return kResultOk; }
    IPlugView *createView(FIDString name) override {
        if (probe::fault("view")) abort();
        return !strcmp(name, ViewType::kEditor) ? new View(handler, settings.gain) : nullptr;
    }
    tresult getMidiControllerAssignment(int32 bus, int16 channel, CtrlNumber cc, ParamID &id) override {
        if (!instrument || bus || channel || (cc != 1 && cc != kPitchBend)) return kResultFalse;
        if (cc == kPitchBend && probe::fault("cc-only")) return kResultFalse;
        id = cc == 1 ? 9 : 10; return kResultOk;
    }
    int32 getNoteExpressionCount(int32 bus, int16) override { return instrument && !bus ? 2 : 0; }
    tresult getNoteExpressionInfo(int32, int16, int32 i, NoteExpressionTypeInfo &info) override {
        info = {}; info.typeId = i ? kTuningTypeID : kVolumeTypeID;
        title(info.title, i ? u"Tuning" : u"Volume"); info.valueDesc = {i ? .5 : .25, 0, 1, 0}; return kResultOk;
    }
    tresult getNoteExpressionStringByValue(int32, int16, uint32 id, double x, String128 out) override {
        return getParamStringByValue(id, x, out);
    }
    tresult getNoteExpressionValueByString(int32, int16, uint32 id, const TChar *s, double &x) override {
        return getParamValueByString(id, const_cast<TChar *>(s), x);
    }
    int32 getUnitCount() override { return 1; }
    tresult getUnitInfo(int32 i, UnitInfo &unit) override {
        if (i) return kInvalidArgument;
        unit = {}; unit.parentUnitId = kNoParentUnitId; unit.programListId = kNoProgramListId;
        title(unit.name, u"Main"); return kResultOk;
    }
    UnitID getSelectedUnit() override { return 0; }
    tresult selectUnit(UnitID id) override { return !id ? kResultOk : kInvalidArgument; }
    tresult getUnitByBus(MediaType, BusDirection, int32, int32, UnitID &id) override { id = 0; return kResultOk; }
    int32 getProgramListCount() override { return 0; }
    tresult getProgramListInfo(int32, ProgramListInfo &) override { return kInvalidArgument; }
    tresult getProgramName(ProgramListID, int32, String128) override { return kInvalidArgument; }
    tresult getProgramInfo(ProgramListID, int32, Vst::CString, String128) override { return kInvalidArgument; }
    tresult hasProgramPitchNames(ProgramListID, int32) override { return kResultFalse; }
    tresult getProgramPitchName(ProgramListID, int32, int16, String128) override { return kInvalidArgument; }
    tresult setUnitProgramData(int32, int32, IBStream *) override { return kNotImplemented; }
};
class Factory final : public IPluginFactory2 {
    tresult queryInterface(const TUID iid, void **obj) override {
        if (same(iid, IPluginFactory2_iid) || same(iid, IPluginFactory_iid) || same(iid, FUnknown_iid)) {
            *obj = this; return kResultOk;
        }
        *obj = nullptr; return kNoInterface;
    }
    uint32 addRef() override { return 1; }
    uint32 release() override { return 1; }
    tresult getFactoryInfo(PFactoryInfo *info) override { *info = PFactoryInfo("BMZ", "", "", 0); return kResultOk; }
    int32 countClasses() override { return 2; }
    tresult getClassInfo(int32 i, PClassInfo *p) override {
        if (i < 0 || i > 1) return kInvalidArgument;
        *p = PClassInfo(ids[i], PClassInfo::kManyInstances, kVstAudioEffectClass, names[i]); return kResultOk;
    }
    tresult getClassInfo2(int32 i, PClassInfo2 *p) override {
        if (i < 0 || i > 1) return kInvalidArgument;
        *p = PClassInfo2(ids[i], PClassInfo::kManyInstances, kVstAudioEffectClass, names[i], 0,
                         i ? "Fx" : "Instrument|Synth", "BMZ", "1", "VST 3.8"); return kResultOk;
    }
    tresult createInstance(FIDString cid, FIDString iid, void **obj) override {
        for (int i = 0; i < 2; ++i) if (same(cid, ids[i])) {
            auto *p = new Processor(!i);
            auto rc = p->queryInterface(iid, obj); p->release(); return rc;
        }
        return kNoInterface;
    }
};
} // namespace
#define EXPORT extern "C" __attribute__((visibility("default")))
EXPORT bool ModuleEntry(void *) { probe::started(); return true; }
EXPORT bool ModuleExit() { return true; }
EXPORT Steinberg::IPluginFactory *GetPluginFactory() { static Factory factory; return &factory; }
