#pragma once
#include "host.hpp"
#include <pluginterfaces/base/ibstream.h>
#include <pluginterfaces/gui/iplugview.h>
#include <pluginterfaces/vst/ivstaudioprocessor.h>
#include <pluginterfaces/vst/ivsteditcontroller.h>
#include <pluginterfaces/vst/ivstevents.h>
#include <pluginterfaces/vst/ivsthostapplication.h>
#include <pluginterfaces/vst/ivstmessage.h>
#include <pluginterfaces/vst/ivstmidicontrollers.h>
#include <pluginterfaces/vst/ivstparameterchanges.h>
#include <pluginterfaces/vst/ivstprocesscontext.h>
#include <pluginterfaces/vst/ivstunits.h>
#include <iconv.h>
#include <deque>
#include <variant>

namespace abi {
using namespace Steinberg;
using namespace Steinberg::Vst;
using std::string;
inline bool same(const TUID a, const TUID b) { return !memcmp(a, b, sizeof(TUID)); }
inline string utf8(const TChar *s) {
    size_t n = 0;
    while (n < 128 && s[n]) ++n;
    char buffer[512], *dst = buffer, *src = reinterpret_cast<char *>(const_cast<TChar *>(s));
    size_t left = sizeof buffer, bytes = n * sizeof(TChar);
    iconv_t cd = iconv_open("UTF-8", "UTF-16LE");
    require(cd != iconv_t(-1), "UTF-16 conversion unavailable");
    size_t rc = iconv(cd, &src, &bytes, &dst, &left);
    iconv_close(cd);
    require(rc != size_t(-1), "Invalid VST3 UTF-16 metadata");
    return string(buffer, dst);
}
inline string hex(const TUID id) {
    constexpr char digits[] = "0123456789ABCDEF";
    string text;
    for (int i = 0; i < 16; ++i) {
        uint8_t b = id[i];
        text += digits[b >> 4]; text += digits[b & 15];
    }
    return text;
}
template<class T> T *query(FUnknown *object, const TUID iid) {
    void *ptr = nullptr;
    if (!object || object->queryInterface(iid, &ptr) != kResultOk) return nullptr;
    return static_cast<T *>(ptr);
}
template<class T> void drop(T *&p) { if (p) p->release(); p = nullptr; }

// The process lists and streams are borrowed for one synchronous ABI call.
// IMessage and its attribute list may instead escape the call.
#define SINGLE_INTERFACE(I) \
    tresult queryInterface(const TUID id, void **out) override { \
        *out = nullptr; \
        if (!same(id, I##_iid) && !same(id, FUnknown_iid)) return kNoInterface; \
        *out = static_cast<I *>(this); addRef(); return kResultOk; \
    }
#define BORROWED(I) SINGLE_INTERFACE(I) \
    uint32 addRef() override { return 1; } \
    uint32 release() override { return 1; }
#define OWNED(I) SINGLE_INTERFACE(I) \
    std::atomic<uint32> refs{1}; \
    uint32 addRef() override { return ++refs; } \
    uint32 release() override { uint32 n = --refs; if (!n) delete this; return n; }

struct Attributes final : IAttributeList {
    OWNED(IAttributeList)
    std::unordered_map<string, std::variant<int64, double, std::u16string, Bytes>> values;
    template<class T> const T *get(AttrID id) const {
        auto i = values.find(id);
        return i == values.end() ? nullptr : std::get_if<T>(&i->second);
    }
    tresult setInt(AttrID id, int64 v) override { values[id] = v; return kResultOk; }
    tresult setFloat(AttrID id, double v) override { values[id] = v; return kResultOk; }
    tresult setString(AttrID id, const TChar *v) override { values[id] = std::u16string(v); return kResultOk; }
    tresult setBinary(AttrID id, const void *data, uint32 n) override {
        if (n > MAX_STATE) return kInvalidArgument;
        auto *p = static_cast<const uint8_t *>(data);
        values[id] = Bytes(p, p + n);
        return kResultOk;
    }
    tresult getInt(AttrID id, int64 &v) override {
        auto *p = get<int64>(id); if (!p) return kResultFalse;
        v = *p; return kResultOk;
    }
    tresult getFloat(AttrID id, double &v) override {
        auto *p = get<double>(id); if (!p) return kResultFalse;
        v = *p; return kResultOk;
    }
    tresult getString(AttrID id, TChar *v, uint32 n) override {
        auto *p = get<std::u16string>(id); if (!p || n < sizeof(TChar)) return kResultFalse;
        size_t count = std::min(p->size(), n / sizeof(TChar) - 1);
        std::copy_n(p->data(), count, v); v[count] = 0; return kResultOk;
    }
    tresult getBinary(AttrID id, const void *&v, uint32 &n) override {
        auto *p = get<Bytes>(id); if (!p) return kResultFalse;
        v = p->data(); n = p->size(); return kResultOk;
    }
};
struct Message final : IMessage {
    OWNED(IMessage)
    string name;
    Attributes *attributes = new Attributes;
    ~Message() { attributes->release(); }
    FIDString getMessageID() override { return name.c_str(); }
    void setMessageID(FIDString id) override { name = id ? id : ""; }
    IAttributeList *getAttributes() override { return attributes; }
};
struct Stream final : IBStream {
    BORROWED(IBStream)
    const uint8_t *input = nullptr;
    size_t size = 0, pos = 0;
    bool failed = false;
    Bytes bytes;
    Stream() = default;
    Stream(const uint8_t *data, size_t n) : input(data), size(n) {}
    tresult read(void *out, int32 count, int32 *got) override {
        if (count < 0) return kInvalidArgument;
        size_t n = std::min(size_t(count), size - std::min(size, pos));
        if (n) memcpy(out, (input ? input : bytes.data()) + pos, n);
        pos += n;
        if (got) *got = n;
        return n || !count ? kResultOk : kResultFalse;
    }
    tresult write(void *src, int32 count, int32 *written) override {
        if (written) *written = 0;
        if (input || count < 0 || size_t(count) > MAX_STATE - pos) { failed = true; return kInvalidArgument; }
        if (pos + count > size) { size = pos + count; bytes.resize(size); }
        if (count) memcpy(bytes.data() + pos, src, count);
        pos += count;
        if (written) *written = count;
        return kResultOk;
    }
    tresult seek(int64 offset, int32 mode, int64 *result) override {
        if (mode < 0 || mode > 2 || offset < -int64(MAX_STATE) || offset > MAX_STATE) return kInvalidArgument;
        int64 target = offset + int64(mode == kIBSeekSet ? 0 : mode == kIBSeekCur ? pos : size);
        if (target < 0 || target > MAX_STATE) return kInvalidArgument;
        pos = target;
        if (result) *result = target;
        return kResultOk;
    }
    tresult tell(int64 *result) override { *result = pos; return kResultOk; }
};
struct EventList final : IEventList {
    BORROWED(IEventList)
    std::vector<Event> events;
    int32 getEventCount() override { return events.size(); }
    tresult getEvent(int32 i, Event &event) override {
        if (i < 0 || size_t(i) >= events.size()) return kInvalidArgument;
        event = events[i]; return kResultOk;
    }
    tresult addEvent(Event &event) override {
        if (events.size() >= MAX_EVENTS) return kResultFalse;
        events.push_back(event); return kResultOk;
    }
};
struct Queue final : IParamValueQueue {
    BORROWED(IParamValueQueue)
    ParamID id = 0;
    std::vector<std::pair<int32, double>> points;
    ParamID getParameterId() override { return id; }
    int32 getPointCount() override { return points.size(); }
    tresult getPoint(int32 i, int32 &at, double &value) override {
        if (i < 0 || size_t(i) >= points.size()) return kInvalidArgument;
        at = points[i].first; value = points[i].second; return kResultOk;
    }
    tresult addPoint(int32 at, double value, int32 &i) override {
        // A controller reset and a new attack can target the same sample.
        // A VST3 parameter has one value there: the last write wins.
        if (!points.empty() && points.back().first == at) {
            i = points.size() - 1; points.back().second = value; return kResultOk;
        }
        if (points.size() >= MAX_EVENTS) return kResultFalse;
        i = points.size(); points.emplace_back(at, value); return kResultOk;
    }
};
struct Changes final : IParameterChanges {
    BORROWED(IParameterChanges)
    std::deque<Queue> queues;
    std::unordered_map<ParamID, size_t> indices;
    void clear() {
        for (size_t i = 0; i < indices.size(); ++i) queues[i].points.clear();
        indices.clear();
    }
    int32 getParameterCount() override { return indices.size(); }
    IParamValueQueue *getParameterData(int32 i) override {
        return i >= 0 && size_t(i) < indices.size() ? &queues[i] : nullptr;
    }
    IParamValueQueue *addParameterData(const ParamID &id, int32 &i) override {
        if (indices.size() >= MAX_EVENTS) return nullptr;
        auto it = indices.emplace(id, indices.size()).first;
        i = it->second;
        if (size_t(i) == queues.size()) queues.emplace_back();
        queues[i].id = id;
        return &queues[i];
    }
    bool add(ParamID id, int32 at, double value) {
        int32 i;
        auto *q = addParameterData(id, i);
        return q && q->addPoint(at, value, i) == kResultOk;
    }
};
#undef SINGLE_INTERFACE
#undef BORROWED
#undef OWNED
} // namespace abi
