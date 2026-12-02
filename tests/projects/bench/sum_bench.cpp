#include <benchmark/benchmark.h>

#include <numeric>
#include <vector>

static void BM_Sum(benchmark::State& state) {
    std::vector<int> v(static_cast<std::size_t>(state.range(0)), 1);
    for (auto _ : state) {
        benchmark::DoNotOptimize(std::accumulate(v.begin(), v.end(), 0));
    }
}
BENCHMARK(BM_Sum)->Arg(64)->Arg(4096);

static void BM_Copy(benchmark::State& state) {
    std::vector<int> v(256, 1);
    for (auto _ : state) {
        std::vector<int> copy = v;
        benchmark::DoNotOptimize(copy.data());
    }
}
BENCHMARK(BM_Copy);
